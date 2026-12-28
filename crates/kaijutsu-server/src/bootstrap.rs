//! Bootstrap a human shell and the shipped characters offline.
//!
//! The root character and its key are written directly, as `init` writes
//! them. Everything else is a `kj` verb, dispatched as that root on a kernel
//! booted offline, so bootstrap does what a person typing in their root would
//! do. Each verb runs only when what it makes is missing, so a second run
//! changes nothing, and a kernel set up by hand is completed rather than
//! overwritten.

use kaijutsu_kernel::kernel_db::KernelDb;
use kaijutsu_kernel::{KjCaller, KjResult};
use russh::keys::ssh_key::PublicKey;

use crate::auth_db::AuthDb;
use crate::offline::{KernelLock, OFFLINE_HOLD_REFUSAL, resolve_caller, resolve_data_dir, settle};
use crate::rpc::SharedKernel;
use crate::ssh::SshServerConfig;

/// The response budget bootstrap gives each model it sets.
const DEFAULT_MAX_TOKENS: u64 = 16384;

/// The shipped character created with no model: its model is a council
/// server, set by hand before the council is enabled. Every other shipped
/// character ([`kaijutsu_kernel::seed_scripts::shipped_characters`]) is a
/// chat character given bootstrap's model.
pub const SHIPPED_JUDGE: &str = "judge";


/// One backend row, and the model the kernel defaults to on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendChoice {
    /// The backend row's name, as `kj backend list` prints it.
    pub name: String,
    /// The wire dialect (`kj backend set --kind`).
    pub kind: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<String>,
    pub key_optional: bool,
}

impl BackendChoice {
    /// The scripted test backend: it needs no key, and with no script it
    /// answers every prompt with one canned sentence.
    pub fn mock(model: &str) -> Self {
        Self {
            name: "mock".to_string(),
            kind: "mock".to_string(),
            model: model.to_string(),
            base_url: None,
            api_key_env: None,
            api_key_file: None,
            key_optional: true,
        }
    }

    /// A provider bootstrap knows by name, with its usual key locations and
    /// its default model. `None` for a kind it does not know.
    pub fn provider(kind: &str) -> Option<Self> {
        let provider = PROVIDERS.iter().find(|p| p.kind == kind)?;
        Some(Self {
            name: provider.kind.to_string(),
            kind: provider.kind.to_string(),
            model: provider.default_model.to_string(),
            base_url: None,
            api_key_env: Some(provider.api_key_env.to_string()),
            api_key_file: Some(provider.api_key_file.to_string()),
            key_optional: false,
        })
    }

    fn set_argv(&self) -> Vec<String> {
        let mut argv = words(&["backend", "set", &self.name, "--kind", &self.kind]);
        let optional = [
            ("--base-url", &self.base_url),
            ("--api-key-env", &self.api_key_env),
            ("--api-key-file", &self.api_key_file),
        ];
        for (flag, value) in optional {
            if let Some(value) = value {
                argv.extend(words(&[flag, value]));
            }
        }
        if self.key_optional {
            argv.push("--key-optional".to_string());
        }
        argv
    }
}

/// A provider whose key bootstrap looks for.
struct Provider {
    kind: &'static str,
    api_key_env: &'static str,
    api_key_file: &'static str,
    default_model: &'static str,
}

/// In order of preference: the first one with a key becomes the default.
const PROVIDERS: &[Provider] = &[
    Provider {
        kind: "anthropic",
        api_key_env: "ANTHROPIC_API_KEY",
        api_key_file: "~/.anthropic-key.txt",
        default_model: "claude-sonnet-5-5",
    },
    Provider {
        kind: "deepseek",
        api_key_env: "DEEPSEEK_API_KEY",
        api_key_file: "~/.deepseek-key",
        default_model: "deepseek-flash",
    },
];

/// Every provider with a key in the environment or its usual key file, in
/// order of preference.
pub fn detect_backends(var: impl Fn(&str) -> bool, file_exists: impl Fn(&str) -> bool) -> Vec<BackendChoice> {
    PROVIDERS
        .iter()
        .filter(|p| var(p.api_key_env) || file_exists(p.api_key_file))
        .filter_map(|p| BackendChoice::provider(p.kind))
        .collect()
}

/// The metadata bootstrap writes for a model it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KnownModel {
    context_window: u64,
    max_tokens: Option<u64>,
    effort: Option<&'static str>,
}

const ANTHROPIC_200K: KnownModel = KnownModel { context_window: 200_000, max_tokens: None, effort: None };
const ANTHROPIC_1M: KnownModel = KnownModel { context_window: 1_000_000, max_tokens: None, effort: None };

/// DeepSeek V4 at effort `high` with a 64K output budget, the API's own
/// default at that effort. Reasoning tokens count against it.
const DEEPSEEK_V4: KnownModel = KnownModel { context_window: 1_000_000, max_tokens: Some(65536), effort: Some("high") };

/// `(kind, model, metadata)`. Windows were read from Anthropic's
/// `GET /v1/models/{id}` (`max_input_tokens`) and from api-docs.deepseek.com.
/// A model missing here gets no model row, so its window stays unknown.
const KNOWN_MODELS: &[(&str, &str, KnownModel)] = &[
    ("anthropic", "claude-haiku-4-5", ANTHROPIC_200K),
    ("anthropic", "claude-haiku-5-5", ANTHROPIC_1M),
    ("anthropic", "claude-opus-4-5", ANTHROPIC_200K),
    ("anthropic", "claude-opus-4-7", ANTHROPIC_1M),
    ("anthropic", "claude-opus-4-8", ANTHROPIC_1M),
    ("anthropic", "claude-opus-5", ANTHROPIC_1M),
    ("anthropic", "claude-opus-5-5", ANTHROPIC_1M),
    ("anthropic", "claude-sonnet-4-6", ANTHROPIC_1M),
    ("anthropic", "claude-sonnet-5", ANTHROPIC_1M),
    ("anthropic", "claude-sonnet-5-5", ANTHROPIC_1M),
    ("anthropic", "claude-fable-5", ANTHROPIC_1M),
    ("anthropic", "claude-fable-5-1", ANTHROPIC_1M),
    ("deepseek", "deepseek-flash", DEEPSEEK_V4),
    ("deepseek", "deepseek-v4-pro", DEEPSEEK_V4),
];

fn known_model(kind: &str, model: &str) -> Option<KnownModel> {
    KNOWN_MODELS.iter().find(|(k, m, _)| *k == kind && *m == model).map(|(_, _, row)| *row)
}

/// What to set up.
#[derive(Clone, Debug)]
pub struct BootstrapOptions {
    /// The root character: the person who runs this kernel.
    pub root: String,
    pub root_key: PublicKey,
    pub key_comment: Option<String>,
    /// The backends to register. The first becomes the kernel default when
    /// the kernel has none. Empty creates chat characters without models.
    pub backends: Vec<BackendChoice>,
}

/// What a bootstrap did.
#[derive(Clone, Debug, Default)]
pub struct BootstrapReport {
    /// Each `kj` line that ran, in order.
    pub ran: Vec<String>,
    /// What the person should know: what was already there, and what is
    /// still missing.
    pub notes: Vec<String>,
}

/// Set up the kernel at `config`'s paths. The kernel must not be serving:
/// this takes the same lock the service takes.
pub async fn bootstrap(config: &SshServerConfig, opts: &BootstrapOptions) -> Result<BootstrapReport, String> {
    let data_dir = resolve_data_dir(config.data_dir.as_deref());
    let _lock = KernelLock::acquire(&data_dir)?;

    let auth_path = config.auth_db_path.clone().unwrap_or_else(AuthDb::default_path);
    {
        let kernel_db = KernelDb::open(data_dir.join("kernel.db"))
            .map_err(|e| format!("open {}: {e}", data_dir.join("kernel.db").display()))?;
        let auth_db = AuthDb::open(&auth_path).map_err(|e| format!("open {}: {e}", auth_path.display()))?;
        crate::init::init_root(&kernel_db, &auth_db, &opts.root, &opts.root_key, opts.key_comment.as_deref())?;
    }

    // On a fresh rc tree, seed the rc scripts first so writing host-only
    // authority.toml does not make the tree look non-empty and skip rc seeding.
    let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
    let rc_empty = !rc_root.exists()
        || std::fs::read_dir(&rc_root)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
    if rc_empty {
        kaijutsu_kernel::seed_scripts::ensure_rc_seed_files(&rc_root)
            .map_err(|e| format!("seed rc files under {}: {e}", rc_root.display()))?;
    }
    // Seed missing host-only authority.toml templates ONLY for never-latched
    // characters (never overwriting existing files or seeding over a missing
    // already-latched character).
    let latched_missing_notes = {
        let db = KernelDb::open(data_dir.join("kernel.db"))
            .map_err(|e| format!("open {}: {e}", data_dir.join("kernel.db").display()))?;
        let states = db
            .list_character_authority_states()
            .map_err(|e| format!("list character authority states: {e}"))?;
        let latched: std::collections::HashSet<String> = states
            .into_iter()
            .filter(|s| s.authority_latched)
            .map(|s| s.name)
            .collect();
        let service = kaijutsu_kernel::authority::AuthorityService::with_root(&rc_root);
        let mut notes = Vec::new();
        for (name, body) in kaijutsu_kernel::authority_seed::authority_templates() {
            if latched.contains(name) {
                if matches!(service.load(name), Ok(None)) {
                    notes.push(format!(
                        "rc/{name}/authority.toml is missing and '{name}' is already latched; bootstrap refused to reseed it — restore the file manually"
                    ));
                }
                continue;
            }
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, name, body)
                .map_err(|e| format!("seed rc/{name}/authority.toml: {e}"))?;
        }
        if latched.contains(&opts.root) {
            if matches!(service.load(&opts.root), Ok(None)) {
                notes.push(format!(
                    "rc/{}/authority.toml is missing and '{}' is already latched; bootstrap refused to reseed it — restore the file manually",
                    opts.root, opts.root
                ));
            }
        } else if let Some(person_body) = kaijutsu_kernel::authority_seed::authority_template("person") {
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, &opts.root, person_body)
                .map_err(|e| format!("seed rc/{}/authority.toml: {e}", opts.root))?;
        }
        notes
    };

    let shared = crate::rpc::create_shared_kernel_with_auth_db(
        config.config_dir.as_deref(),
        &config.config_mounts,
        config.data_dir.as_deref(),
        Some(&auth_path),
        &config.rw_mounts,
        &config.unlisted,
    )
    .await
    .map_err(|e| format!("boot the kernel: {e}"))?;
    shared.kernel.refuse_holds(OFFLINE_HOLD_REFUSAL);

    let result = match resolve_caller(&shared, Some(&opts.root), None) {
        Ok(caller) => run_plan(&shared, &caller, opts).await.map(|mut report| {
            report.notes.extend(latched_missing_notes);
            report
        }),
        Err(e) => Err(e),
    };
    // Settle either way. A verb's refusal is the error to report; a settle
    // failure after it is added rather than put in its place.
    match (result, settle(&shared).await) {
        (Ok(report), Ok(())) => Ok(report),
        (Ok(_), Err(settled)) => Err(settled),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(settled)) => Err(format!("{e}; then {settled}")),
    }
}

/// Plan each missing piece from what the kernel holds now, and run it.
/// Planning reads the database between verbs, so a verb sees the rows the
/// one before it wrote.
async fn run_plan(shared: &SharedKernel, caller: &KjCaller, opts: &BootstrapOptions) -> Result<BootstrapReport, String> {
    let mut report = BootstrapReport::default();

    for backend in &opts.backends {
        let exists = read(shared, |db| db.get_backend_by_name(&backend.name))?.is_some();
        if exists {
            report.notes.push(format!(
                "backend '{}' is already set; `kj backend set {} …` changes it",
                backend.name, backend.name
            ));
        } else {
            dispatch(shared, caller, backend.set_argv(), &mut report).await?;
        }
        let row = read(shared, |db| db.get_backend_by_name(&backend.name))?
            .ok_or_else(|| format!("no '{}' backend row after setting it", backend.name))?;
        let models = read(shared, |db| db.list_backend_models(row.backend_id))?;
        if !models.iter().any(|m| m.model_id == backend.model) {
            let Some(known) = known_model(&backend.kind, &backend.model) else {
                report.notes.push(format!(
                    "bootstrap does not know the context window of {}/{}; `kj backend model set {} {} \
                     --context-window <tokens>` records it for new contexts",
                    backend.name, backend.model, backend.name, backend.model
                ));
                continue;
            };
            let mut argv = words(&[
                "backend",
                "model",
                "set",
                &backend.name,
                &backend.model,
                "--context-window",
                &known.context_window.to_string(),
            ]);
            if let Some(max_tokens) = known.max_tokens {
                argv.extend(words(&["--max-tokens", &max_tokens.to_string()]));
            }
            if let Some(effort) = known.effort {
                argv.extend(words(&["--effort", effort]));
            }
            dispatch(shared, caller, argv, &mut report).await?;
        }
    }

    let first = opts.backends.first();
    create_shipped_characters(shared, caller, opts, first, &mut report).await?;

    report.notes.push(format!(
        "{} runs as a human shell. Use `kj context create astra --name astra` for a separate model context.",
        opts.root
    ));
    Ok(report)
}

/// Create each shipped character that does not exist, with `--rc <its
/// name>`: a chat character with bootstrap's first model, the judge with
/// none. An existing character is left alone and named in one note. With no
/// model, a note names the verb that gives each created chat character one.
async fn create_shipped_characters(
    shared: &SharedKernel,
    caller: &KjCaller,
    opts: &BootstrapOptions,
    model: Option<&BackendChoice>,
    report: &mut BootstrapReport,
) -> Result<(), String> {
    let mut existing = Vec::new();
    let mut without_model = Vec::new();
    for name in kaijutsu_kernel::seed_scripts::shipped_characters() {
        if name == opts.root {
            existing.push(format!("{name} (the root character)"));
            continue;
        }
        if read(shared, |db| db.get_character_by_name(name))?.is_some() {
            existing.push(name.to_string());
            continue;
        }
        let mut argv = words(&["character", "create", name, "--rc", name]);
        match model {
            Some(backend) if name != SHIPPED_JUDGE => argv.extend(words(&[
                "--model", &format!("{}/{}", backend.name, backend.model), "--max-tokens", &DEFAULT_MAX_TOKENS.to_string(),
            ])),
            None if name != SHIPPED_JUDGE => without_model.push(name),
            _ => {}
        }
        dispatch(shared, caller, argv, report).await?;
    }
    if !existing.is_empty() {
        let verb = if existing.len() == 1 { "already exists" } else { "already exist" };
        report.notes.push(format!(
            "{} {verb}; bootstrap leaves an existing character as it is, its rc directory and model included",
            existing.join(", ")
        ));
    }
    if !without_model.is_empty() {
        let verbs: Vec<String> =
            without_model.iter().map(|name| format!("`kj character model set {name} <backend>/<model>`")).collect();
        report.notes.push(format!("These characters have no model yet: {}", verbs.join(", ")));
    }
    Ok(())
}

fn read<T>(
    shared: &SharedKernel,
    f: impl FnOnce(&KernelDb) -> kaijutsu_kernel::kernel_db::KernelDbResult<T>,
) -> Result<T, String> {
    f(&shared.kernel_db.lock()).map_err(|e| format!("read kernel.db: {e}"))
}

/// Run one verb as the root. A refusal stops the bootstrap and names the
/// line that failed.
async fn dispatch(
    shared: &SharedKernel,
    caller: &KjCaller,
    argv: Vec<String>,
    report: &mut BootstrapReport,
) -> Result<(), String> {
    let line = format!("kj {}", argv.join(" "));
    match shared.kj_dispatcher.dispatch(&argv, caller).await {
        KjResult::Ok { .. } | KjResult::Switch(..) => {
            report.ran.push(line);
            Ok(())
        }
        KjResult::Err(message) => Err(format!("{line}: {message}")),
        KjResult::Latch { message, .. } => Err(format!("{line}: confirmation required ({message})")),
    }
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_finds_each_provider_with_a_key_in_preference_order() {
        let found = detect_backends(|var| var == "DEEPSEEK_API_KEY", |file| file == "~/.anthropic-key.txt");
        let kinds: Vec<&str> = found.iter().map(|b| b.kind.as_str()).collect();
        assert_eq!(kinds, ["anthropic", "deepseek"]);
        assert!(detect_backends(|_| false, |_| false).is_empty());
    }

    #[test]
    fn each_provider_default_model_has_known_metadata() {
        for provider in PROVIDERS {
            assert!(known_model(provider.kind, provider.default_model).is_some(), "{}", provider.default_model);
        }
    }

    #[test]
    fn a_provider_row_names_both_key_sources() {
        let argv = BackendChoice::provider("deepseek").unwrap().set_argv();
        assert_eq!(
            argv.join(" "),
            "backend set deepseek --kind deepseek --api-key-env DEEPSEEK_API_KEY --api-key-file ~/.deepseek-key"
        );
    }
}
