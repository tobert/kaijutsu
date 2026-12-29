//! Kaijutsu server binary
//!
//! SSH + Cap'n Proto RPC server for kaijutsu. `kaijutsu-server --help` and
//! `kaijutsu-server kj --help` are the published reference; `docs/operating.md`
//! explains the offline `kj` runner in full.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use kaijutsu_kernel::kernel_db::KernelDb;
use kaijutsu_kernel::KernelMode;
use kaijutsu_server::config_mounts::ConfigMounts;
use kaijutsu_server::constants::DEFAULT_SSH_PORT;
use kaijutsu_server::offline::{KjRunArgs, run_kj};
use kaijutsu_server::rpc::kernel_data_dir;
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use russh::keys::ssh_key::{self, HashAlg};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt};

#[derive(Parser)]
#[command(
    name = "kaijutsu-server",
    about = "SSH + Cap'n Proto server for kaijutsu",
    long_about = "With no subcommand, runs the SSH server. It refuses to start until \
        `bootstrap` or `init` has created a root character.",
    after_help = "EXAMPLES:\n    \
        kaijutsu-server                                              run on the default port\n    \
        kaijutsu-server --port 2222                                  run on port 2222\n    \
        kaijutsu-server bootstrap                                    before the first start\n    \
        kaijutsu-server init --as ann --key ~/.ssh/id_ed25519.pub    the root alone, no model\n    \
        kaijutsu-server add-key ~/.ssh/actor.pub --as actor          bind a key to a non-root character\n    \
        kaijutsu-server list-keys                                    keys, their principals and effective rights\n    \
        kaijutsu-server list-characters\n    \
        kaijutsu-server pair-qr --host 100.64.0.10 --as console\n    \
        kaijutsu-server rc reseed                                    install anything missing\n    \
        kaijutsu-server rc reseed --diff                             show installed vs shipped, write nothing\n    \
        kaijutsu-server skills reseed                                install missing skill Markdown\n    \
        kaijutsu-server skills reseed --diff                         show installed skills vs shipped, write nothing\n    \
        kaijutsu-server kj -- character create bob --root\n    \
        kaijutsu-server kj --as ann -- context create banto\n\n\
        DATABASES:\n    \
        Keys live in <data-home>/kaijutsu/auth.db\n    \
        Characters live in <data-home>/kaijutsu/kernel/kernel.db\n    \
        <data-home> is $XDG_DATA_HOME, or ~/.local/share when unset."
)]
struct Cli {
    #[command(flatten)]
    paths: PathArgs,
    #[command(flatten)]
    confinement: ConfinementArgs,
    /// Serve a headless kernel: one that runs with little input from people,
    /// as under a harness. A coder's turn runs until it calls `done`, even
    /// when a person prompted it. Only the serving default reads this.
    #[arg(long)]
    headless: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

/// Startup confinement mode and limits. Only the serving default reads these;
/// values may also be set via the corresponding `KAIJUTSU_*` environment variables.
#[derive(Args)]
struct ConfinementArgs {
    /// Process confinement mode: `auto` degrades once at startup to nice
    /// fallback if no exclusive delegated cgroup v2 anchor exists; `required`
    /// fails startup loudly. Env: KAIJUTSU_CONFINEMENT. Default: auto.
    #[arg(long, value_enum, value_name = "MODE")]
    confinement: Option<ConfinementModeArg>,

    /// Hard memory ceiling (`memory.max`) for external commands in `exec/`,
    /// in bytes or with K/M/G suffix (for example `32G`). Size strictly below
    /// the unit's `MemoryMax`. Env: KAIJUTSU_EXEC_MEMORY_MAX.
    #[arg(long, value_name = "BYTES")]
    exec_memory_max: Option<String>,

    /// Soft memory throttle threshold (`memory.high`) for `exec/`, in bytes
    /// or with K/M/G suffix. Env: KAIJUTSU_EXEC_MEMORY_HIGH.
    #[arg(long, value_name = "BYTES")]
    exec_memory_high: Option<String>,

    /// `cpu.weight` (1..=10000) for external commands in `exec/`.
    /// Env: KAIJUTSU_EXEC_CPU_WEIGHT. Default: 50.
    #[arg(long, value_name = "WEIGHT")]
    exec_cpu_weight: Option<u16>,

    /// `cpu.weight` (1..=10000) for the server and MCP servers in `service/`.
    /// Env: KAIJUTSU_SERVICE_CPU_WEIGHT. Default: 200.
    #[arg(long, value_name = "WEIGHT")]
    service_cpu_weight: Option<u16>,

    /// Maximum descendant PIDs (`pids.max`) inside `exec/`.
    /// Env: KAIJUTSU_EXEC_PIDS_MAX. Default: 4096.
    #[arg(long, value_name = "COUNT")]
    exec_pids_max: Option<u64>,

    /// Maximum concurrent external command launches admitted above `pre_exec`
    /// migration. Env: KAIJUTSU_MAX_CONCURRENT_LAUNCHES. Default: 32.
    #[arg(long, value_name = "COUNT")]
    max_concurrent_launches: Option<usize>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ConfinementModeArg {
    Auto,
    Required,
}

impl From<ConfinementModeArg> for kaijutsu_confinement::ConfinementMode {
    fn from(arg: ConfinementModeArg) -> Self {
        match arg {
            ConfinementModeArg::Auto => Self::Auto,
            ConfinementModeArg::Required => Self::Required,
        }
    }
}

fn parse_byte_size(raw: &str, flag: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag}: empty byte size"));
    }
    let (digits, mult) = match trimmed.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1024u64),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1024u64 * 1024),
        Some(b'g' | b'G') => (&trimmed[..trimmed.len() - 1], 1024u64 * 1024 * 1024),
        Some(b't' | b'T') => (&trimmed[..trimmed.len() - 1], 1024u64 * 1024 * 1024 * 1024),
        _ => (trimmed, 1u64),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|e| format!("{flag}: invalid byte size '{raw}': {e}"))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("{flag}: byte size '{raw}' overflows u64"))
}

fn env_var_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn parse_env<T: std::str::FromStr>(name: &str) -> Result<Option<T>, String>
where
    T::Err: std::fmt::Display,
{
    match env_var_opt(name) {
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|e| format!("{name}: invalid value '{raw}': {e}")),
        None => Ok(None),
    }
}

fn resolve_confinement_config(
    args: &ConfinementArgs,
) -> Result<(kaijutsu_confinement::ConfinementMode, kaijutsu_confinement::ExecLimits), String> {
    let mode = match args.confinement {
        Some(m) => m.into(),
        None => match env_var_opt("KAIJUTSU_CONFINEMENT").as_deref().map(str::trim) {
            None | Some("auto") | Some("Auto") => kaijutsu_confinement::ConfinementMode::Auto,
            Some("required") | Some("Required") => kaijutsu_confinement::ConfinementMode::Required,
            Some(other) => {
                return Err(format!(
                    "KAIJUTSU_CONFINEMENT: expected 'auto' or 'required', got '{other}'"
                ));
            }
        },
    };
    let mut limits = kaijutsu_confinement::ExecLimits::default();
    if let Some(raw) = args.exec_memory_max.as_deref() {
        limits.exec_memory_max_bytes = Some(parse_byte_size(raw, "--exec-memory-max")?);
    } else if let Some(raw) = env_var_opt("KAIJUTSU_EXEC_MEMORY_MAX") {
        limits.exec_memory_max_bytes = Some(parse_byte_size(&raw, "KAIJUTSU_EXEC_MEMORY_MAX")?);
    }
    if let Some(raw) = args.exec_memory_high.as_deref() {
        limits.exec_memory_high_bytes = Some(parse_byte_size(raw, "--exec-memory-high")?);
    } else if let Some(raw) = env_var_opt("KAIJUTSU_EXEC_MEMORY_HIGH") {
        limits.exec_memory_high_bytes = Some(parse_byte_size(&raw, "KAIJUTSU_EXEC_MEMORY_HIGH")?);
    }
    if let Some(w) = args.exec_cpu_weight {
        limits.exec_cpu_weight = w;
    } else if let Some(w) = parse_env::<u16>("KAIJUTSU_EXEC_CPU_WEIGHT")? {
        limits.exec_cpu_weight = w;
    }
    if let Some(w) = args.service_cpu_weight {
        limits.service_cpu_weight = w;
    } else if let Some(w) = parse_env::<u16>("KAIJUTSU_SERVICE_CPU_WEIGHT")? {
        limits.service_cpu_weight = w;
    }
    if let Some(n) = args.exec_pids_max {
        limits.exec_pids_max = Some(n);
    } else if let Some(n) = parse_env::<u64>("KAIJUTSU_EXEC_PIDS_MAX")? {
        limits.exec_pids_max = Some(n);
    }
    if let Some(n) = args.max_concurrent_launches {
        limits.max_concurrent_launches = n;
    } else if let Some(n) = parse_env::<usize>("KAIJUTSU_MAX_CONCURRENT_LAUNCHES")? {
        limits.max_concurrent_launches = n;
    }
    Ok((mode, limits))
}

/// Flags every subcommand accepts, but only the serving default, `rc reseed`,
/// `skills reseed`, `kj`, and `bootstrap` actually read: where the `/config` trees and read-write
/// workspaces come from, and the port the serving default binds. May appear
/// before or after a subcommand name. The direct-database commands (`init`,
/// `add-key`, `list-keys`, `list-characters`) always read
/// the default XDG paths and ignore these.
#[derive(Args)]
struct PathArgs {
    /// Where the /config trees live. Each tree is a subdirectory unless
    /// pointed elsewhere by --mount or <config-root>/mounts.toml. Default:
    /// $XDG_CONFIG_HOME/kaijutsu/config, or ~/.config/kaijutsu/config when
    /// XDG_CONFIG_HOME is unset.
    #[arg(long, global = true, value_name = "DIR")]
    config_root: Option<PathBuf>,

    /// Point one /config tree at a host directory, e.g.
    /// --mount /config/rc=./assets/defaults/rc. Repeatable. Beats
    /// <config-root>/mounts.toml for that tree.
    #[arg(long, global = true, value_name = "TREE=DIR")]
    mount: Vec<String>,

    /// Mount a host directory read-write at the same path in the kernel, so
    /// file tools may write there. Repeatable. This is a workspace, not a
    /// /config tree.
    #[arg(long, global = true, value_name = "DIR")]
    rw_mount: Vec<PathBuf>,

    /// SSH port for the serving default.
    #[arg(long, global = true, default_value_t = DEFAULT_SSH_PORT)]
    port: u16,
}

/// The roles an operator may assign; `unknown` is what no assignment leaves.
#[derive(Clone, Copy, clap::ValueEnum)]
enum KeyRoleArg {
    User,
    Agent,
    Kaishd,
    Device,
    Audio,
    Video,
    Unknown,
}

impl From<KeyRoleArg> for kaijutsu_server::auth_db::KeyRole {
    fn from(arg: KeyRoleArg) -> Self {
        match arg {
            KeyRoleArg::User => Self::User,
            KeyRoleArg::Agent => Self::Agent,
            KeyRoleArg::Kaishd => Self::Kaishd,
            KeyRoleArg::Device => Self::Device,
            KeyRoleArg::Audio => Self::Audio,
            KeyRoleArg::Video => Self::Video,
            KeyRoleArg::Unknown => Self::Unknown,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Create the human console, bind its key and seed missing model characters.
    /// Stop the server first. Existing model characters keep their settings.
    Bootstrap(BootstrapArgs),
    /// With the server stopped, archive the former model console and name
    /// the existing person and their shell console. Keeps their key and ID.
    ConsolidateConsole {
        /// Current human character name.
        #[arg(long = "as")]
        owner: String,
        /// Full context ID of the model console to archive.
        #[arg(long)]
        replace: String,
    },
    /// Create the kernel's root character and bind its public key. Run once,
    /// with the service stopped, before the first start.
    Init {
        /// The character to make root. Becomes a new character, or an
        /// existing live one made root, keeping its principal id.
        #[arg(long = "as", value_name = "NAME")]
        as_name: Option<String>,
        /// The public key file to bind, in OpenSSH format.
        #[arg(long, value_name = "FILE")]
        key: Option<String>,
    },
    /// Bind a public key to an existing character. Never mints one — its
    /// principal id must already exist (`kj character create <name>`).
    ///
    /// A `kaishd` key can open only the execution provider subsystem. Other
    /// keys have their character's full SSH and RPC authority. Binding to a
    /// root character (a person) therefore needs an explicit `--role`.
    /// `--role user` also needs `--fingerprint` equal to the key's own
    /// fingerprint, which `ssh-keygen -lf <file>` prints. Nothing is changed
    /// when a check fails. Without `--role`, a non-root character's key is
    /// bound with role `unknown`.
    ///
    /// Example: `kaijutsu-server add-key /work/example/new.pub --as '<root-name>' --role user --fingerprint 'SHA256:...'`
    AddKey {
        /// The public key file to bind, in OpenSSH format.
        pubkey_file: String,
        /// The character to bind the key to. Required.
        #[arg(long = "as", value_name = "NAME")]
        as_name: String,
        /// Move an already-bound key to this character instead of refusing.
        /// A rebind resets the role to `unknown` unless `--role` is given.
        #[arg(long)]
        rebind: bool,
        /// What the key is for: `user` (a person's own key; may approve
        /// console assist proposals), `agent` (a bridge or MCP seat key),
        /// `device` (XR headset or control-surface key), `audio` / `video`
        /// (rig daemon keys), `kaishd` (execution provider), or `unknown`
        /// (unclassified; approves nothing). Required when `--as` names a root character.
        #[arg(long, value_enum)]
        role: Option<KeyRoleArg>,
        /// The key's SHA256 fingerprint, as `ssh-keygen -lf <file>` prints
        /// it. Required with `--role user`; must equal the fingerprint of
        /// the key file, or nothing is changed.
        #[arg(long, value_name = "SHA256:...")]
        fingerprint: Option<String>,
    },
    /// Set the role of an already-bound key, by fingerprint. Host-only: no
    /// kj verb or RPC changes a role, so a session cannot promote its own key.
    ///
    /// Setting `user` also needs `--as <name>`, the character the key is bound
    /// to; a different name changes nothing. Setting `agent`, `device`, `audio`, `video`, `kaishd` or
    /// `unknown` needs no `--as`.
    ///
    /// Example: `kaijutsu-server set-key-role 'SHA256:...' user --as '<root-name>'`
    SetKeyRole {
        /// The key's fingerprint, as `list-keys` prints it.
        fingerprint: String,
        /// The role to set.
        #[arg(value_enum)]
        role: KeyRoleArg,
        /// The character the key is bound to. Required for `user`; when
        /// given, it must match the key's current binding.
        #[arg(long = "as", value_name = "NAME")]
        as_name: Option<String>,
    },
    /// Tie an agent's key to the person it works for, so that agent may make
    /// and end its own seat under that person's root console, and nothing else.
    /// Host-only, like every key change: no kj verb, RPC or MCP tool does it.
    /// Nothing is enrolled by default, and no key is enrolled by being old,
    /// by name or by its role.
    ///
    /// `--as` names the agent's character, which must be the one the key is
    /// bound to and not a root; `--owner` names the person, a live root
    /// character. Both are checked against the key before anything is written.
    /// A `user` or `kaishd` key is refused, and so is an already enrolled key:
    /// revoke it first. To rotate, enroll the new key and revoke the old one.
    ///
    /// Example: `kaijutsu-server enroll-agent-key 'SHA256:...' --as '<agent-name>' --owner '<root-name>'`
    EnrollAgentKey {
        /// The agent key's fingerprint, as `list-keys` prints it.
        fingerprint: String,
        /// The agent's character, the one the key is bound to.
        #[arg(long = "as", value_name = "NAME")]
        as_name: String,
        /// The person the agent works for: a live root character.
        #[arg(long, value_name = "NAME")]
        owner: String,
    },
    /// End a key's enrollment. The agent's next call from a root console is
    /// refused; seats it already has are untouched. Host-only.
    ///
    /// Example: `kaijutsu-server revoke-agent-key 'SHA256:...'`
    RevokeAgentKey {
        /// The agent key's fingerprint, as `list-keys` prints it.
        fingerprint: String,
    },
    /// Delete one key by its exact fingerprint, along with its agent
    /// enrollment. Host-only: no kj verb or RPC removes a key. A fingerprint
    /// that no key has changes nothing and fails.
    ///
    /// The fingerprint is matched whole: no pattern, comment or character
    /// name selects a key. The key's character is untouched, and sessions
    /// already signed in with the key stay connected until they end.
    ///
    /// Example: `kaijutsu-server remove-key 'SHA256:...'`
    RemoveKey {
        /// The key's full fingerprint, as `list-keys` prints it.
        fingerprint: String,
    },
    /// List every bound fingerprint with its character, role and effective
    /// rights, including provider-only access for `kaishd` keys.
    ListKeys,
    /// List characters from kernel.db, read-only. Works with the service
    /// stopped — the lockout-recovery path.
    ListCharacters,
    /// Print a pairing QR code and `kaijutsu://pair` URI for mobile clients.
    /// Reads the server's SSH host key to embed its SHA256 fingerprint for
    /// pinned verification on first connect.
    PairQr {
        /// Hostname or tailnet IP mobile clients should connect to.
        #[arg(long)]
        host: String,
        /// Character / SSH user to prefill on the mobile client.
        #[arg(long = "as", default_value = "console", value_name = "NAME")]
        as_name: String,
        /// Optional display label for the mobile saved-servers list.
        #[arg(long)]
        name: Option<String>,
        /// Path to the server's SSH host key (defaults to ~/.local/share/kaijutsu/host_key).
        #[arg(long, value_name = "FILE")]
        host_key: Option<PathBuf>,
        /// Invert blocks for light-background terminals.
        #[arg(long)]
        invert: bool,
        /// Print only the `kaijutsu://pair?...` URI without QR blocks.
        #[arg(long)]
        uri_only: bool,
    },
    /// Host-only character authority files (`rc/<character>/authority.toml`).
    /// No running kernel needed.
    Authority {
        #[command(subcommand)]
        command: AuthorityCommand,
    },
    /// rc scripts. No running kernel needed.
    Rc {
        #[command(subcommand)]
        command: RcCommand,
    },
    /// Markdown skills under /config/skills. No running kernel needed.
    Skills {
        #[command(subcommand)]
        command: SkillsCommand,
    },
    /// With the server stopped, delete legacy unreferenced `File` documents
    /// and run `VACUUM` on `kernel.db`. Requires a verified sealed `--backup`
    /// (pass `--create-backup` to create and verify one with `VACUUM INTO`).
    CleanupStorage {
        /// Path to the sealed backup database file.
        #[arg(long, value_name = "FILE")]
        backup: Option<PathBuf>,
        /// Create a new backup at `--backup` via `VACUUM INTO` and verify it
        /// before deleting anything. Refuses to overwrite an existing file.
        #[arg(long)]
        create_backup: bool,
        /// List orphan `File` documents without modifying the database.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run one kj verb against a stopped kernel: boots the same kernel the
    /// service boots, minus serving, dispatches the verb as the named root
    /// character, prints the result, settles the kernel, and exits. A verb
    /// that admits a model turn (`kj drive`) holds the command until the
    /// turn ends.
    Kj(KjCliArgs),
}

#[derive(Subcommand)]
enum AuthorityCommand {
    /// Read-only report comparing every live character and its contexts'
    /// `context_bindings` against `rc/<character>/authority.toml`. Exits
    /// non-zero if any non-internal character lacks a valid authority file.
    /// Never writes files or auto-copies runtime grants.
    Check {
        /// Directory containing `kernel.db`. Defaults to the kernel data dir.
        #[arg(long, value_name = "DIR")]
        data: Option<PathBuf>,
        /// Host directory mounted at `/config/rc`.
        #[arg(long, value_name = "DIR")]
        rc: Option<PathBuf>,
        /// Print the full report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write shipped `authority.toml` templates ONLY for never-latched live
    /// characters that do not already have a file. Never seeds over a missing
    /// already-latched character; preserves revocations and activations.
    Seed {
        /// Directory containing `kernel.db`. Defaults to the kernel data dir.
        #[arg(long, value_name = "DIR")]
        data: Option<PathBuf>,
        /// Host directory mounted at `/config/rc`.
        #[arg(long, value_name = "DIR")]
        rc: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RcCommand {
    /// Install the embedded rc scripts into the rc tree. Installs anything
    /// absent, and names files that differ from their default, leaving them
    /// alone. --force overwrites those. A path with a <path>.keep file beside
    /// it is left as it is, present, edited, or absent, even with --force.
    /// --diff only reads: it prints how the installed tree differs from the
    /// embedded defaults and changes nothing.
    Reseed {
        /// Also overwrite files that differ from their embedded default.
        #[arg(long, short = 'f', conflicts_with = "diff")]
        force: bool,
        /// Print how the installed tree differs from the embedded defaults
        /// (installed is the old side, shipped the new) and write nothing.
        /// Cannot be combined with --force.
        #[arg(long)]
        diff: bool,
        /// Seed this directory instead of the /config/rc tree the path
        /// flags would otherwise resolve.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum SkillsCommand {
    /// Install the embedded skill Markdown into the skills tree. Installs
    /// anything absent, and names files that differ from their default,
    /// leaving them alone. --force overwrites them. A path with a
    /// <path>.keep file beside it is left as it is, present, edited, or
    /// absent, even with --force. --diff only reads: it prints how the
    /// installed tree differs from the embedded defaults and changes nothing.
    Reseed {
        /// Also overwrite files that differ from their embedded default.
        /// Never follows a symlink out of the skills tree.
        #[arg(long, short = 'f', conflicts_with = "diff")]
        force: bool,
        /// Print how the installed skills tree differs from the embedded
        /// defaults (installed is the old side, shipped the new) and write
        /// nothing. Cannot be combined with --force.
        #[arg(long)]
        diff: bool,
        /// Seed this directory instead of the /config/skills tree the path
        /// flags would otherwise resolve.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

#[derive(Args)]
struct BootstrapArgs {
    /// The human character and its shell label. Defaults to console.
    #[arg(long = "as", value_name = "NAME")]
    as_name: Option<String>,

    /// Your public key, in OpenSSH format.
    #[arg(long, value_name = "FILE", default_value = "~/.ssh/id_ed25519.pub")]
    key: String,

    /// Provider for new chat characters: anthropic or deepseek. Default: each
    /// provider whose key is in its environment variable
    /// (ANTHROPIC_API_KEY, DEEPSEEK_API_KEY) or its key file
    /// (~/.anthropic-key.txt, ~/.deepseek-key), the first one found as the
    /// default.
    #[arg(long, value_name = "KIND")]
    backend: Option<String>,

    /// The model each shipped chat character is created with. Default:
    /// claude-sonnet-5-5 or deepseek-flash.
    #[arg(long, value_name = "ID")]
    model: Option<String>,

    /// The file holding the --backend provider's key, as the kernel sees it
    /// (~ expanded where the kernel runs).
    #[arg(long, value_name = "FILE", requires = "backend")]
    api_key_file: Option<String>,

    /// Create chat characters without a model. Add one later from your root with
    /// `kj backend set`, or ask bootstrap again with a key.
    #[arg(long, conflicts_with_all = ["backend", "model"])]
    no_model: bool,
}

#[derive(Args)]
struct KjCliArgs {
    /// The root character to act as. Required and refused with the full
    /// list when more than one live root character exists; omit when there
    /// is exactly one.
    #[arg(long = "as", value_name = "NAME")]
    as_character: Option<String>,

    /// Run the verb from another context instead of the caller's root
    /// context — '.', a label, or a hex id prefix, the way `kj` resolves a
    /// context reference anywhere else.
    #[arg(long, value_name = "CONTEXT")]
    context: Option<String>,

    /// Print the result's structured data as JSON instead of its message.
    #[arg(long)]
    json: bool,

    /// The kj verb and its arguments, exactly as at a kj prompt — for
    /// example `character create bob --root`. Must follow `--`.
    #[arg(last = true, required = true, value_name = "ARGV")]
    argv: Vec<String>,
}

fn main() -> ExitCode {
    // Parse before configuring tracing or building the Tokio runtime so `kj`
    // defaults to `warn` and confinement initializes while this process is
    // still single-threaded.
    let cli = Cli::parse();
    let confinement = if cli.command.is_none() {
        let (mode, limits) = match resolve_confinement_config(&cli.confinement) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("confinement: {e}");
                return ExitCode::FAILURE;
            }
        };
        match kaijutsu_confinement::ConfinementHandle::init(mode, limits) {
            Ok(handle) => Some(handle),
            Err(e) => {
                eprintln!("confinement: {e:#}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    // Worker threads need KAISH_RC_THREAD_STACK for the console genesis `create` rc chain.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("kaijutsu-server-worker")
        .thread_stack_size(kaijutsu_kernel::KAISH_RC_THREAD_STACK)
        .enable_all()
        .build()
        .expect("build the server's tokio runtime");
    runtime.block_on(async_main(cli, confinement))
}

async fn async_main(
    cli: Cli,
    confinement: Option<kaijutsu_confinement::ConfinementHandle>,
) -> ExitCode {
    let is_kj = matches!(cli.command, Some(Command::Kj(_) | Command::Bootstrap(_)));
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(kaijutsu_server::offline::default_log_directive(is_kj)));

    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr));

    let _otel_guard = kaijutsu_telemetry::init_subscriber(registry, "kaijutsu-server");

    // `ConfinementHandle::init` ran before the tracing subscriber existed, so
    // emit the selected backend or degradation reason once now.
    if let Some(ref handle) = confinement {
        let status = handle.backend_status();
        match status.kind {
            kaijutsu_confinement::BackendKind::CgroupV2 => {
                tracing::info!(
                    anchor = ?status.anchor_path,
                    controllers = ?status.controllers,
                    "process confinement active: cgroup-v2"
                );
            }
            kaijutsu_confinement::BackendKind::ProcessPriority => {
                tracing::warn!(
                    reason = ?status.degraded_reason,
                    "process confinement degraded once at startup: process-priority"
                );
            }
        }
    }

    let PathArgs { config_root, mount, rw_mount, port } = cli.paths;

    match cli.command {
        None => {
            let mode = if cli.headless { KernelMode::Headless } else { KernelMode::Interactive };
            let confinement = confinement.expect("confinement initialized for serving mode");
            run_server(port, config_root, mount, rw_mount, mode, confinement).await
        }
        Some(Command::CleanupStorage { backup, create_backup, dry_run }) => {
            let data_dir = kernel_data_dir();
            let _lock = match kaijutsu_server::offline::KernelLock::acquire(&data_dir) {
                Ok(lock) => lock,
                Err(e) => {
                    eprintln!("cleanup-storage: stop the server first ({e})");
                    return ExitCode::FAILURE;
                }
            };
            let db_path = data_dir.join("kernel.db");
            match kaijutsu_kernel::kernel_db::storage_cleanup::cleanup_orphan_file_documents_and_vacuum(
                &db_path,
                backup.as_deref(),
                create_backup,
                dry_run,
            ) {
                Ok(report) => {
                    if report.dry_run {
                        println!("dry-run (read-only): {} unreferenced file document(s) would be deleted", report.deleted_documents.len());
                        for id in &report.deleted_documents {
                            println!("  {id}");
                        }
                        ExitCode::SUCCESS
                    } else if let Some(err) = report.vacuum_error {
                        eprintln!(
                            "cleanup-storage: deleted {} unreferenced file document(s), but VACUUM failed: {err}",
                            report.deleted_documents.len()
                        );
                        ExitCode::FAILURE
                    } else {
                        println!(
                            "deleted {} unreferenced file document(s); kernel.db {} -> {} bytes",
                            report.deleted_documents.len(),
                            report.bytes_before,
                            report.bytes_after
                        );
                        ExitCode::SUCCESS
                    }
                }
                Err(e) => {
                    eprintln!("cleanup-storage: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(Command::Bootstrap(args)) => cmd_bootstrap(args, config_root, &mount, rw_mount).await,
        Some(Command::ConsolidateConsole { owner, replace }) => {
            match kaijutsu_server::offline::consolidate_console(&kernel_data_dir(), &owner, &replace) {
                Ok(id) => { println!("console/console {id}"); ExitCode::SUCCESS }
                Err(e) => { eprintln!("consolidate-console: {e}"); ExitCode::FAILURE }
            }
        }
        Some(Command::Init { as_name, key }) => cmd_init(as_name, key, config_root, &mount),
        Some(Command::AddKey { pubkey_file, as_name, rebind, role, fingerprint }) => {
            cmd_add_key(pubkey_file, as_name, rebind, role.map(Into::into), fingerprint)
        }
        Some(Command::SetKeyRole { fingerprint, role, as_name }) => {
            cmd_set_key_role(&fingerprint, role.into(), as_name)
        }
        Some(Command::EnrollAgentKey { fingerprint, as_name, owner }) => cmd_enroll_agent_key(&fingerprint, &as_name, &owner),
        Some(Command::RevokeAgentKey { fingerprint }) => cmd_revoke_agent_key(&fingerprint),
        Some(Command::RemoveKey { fingerprint }) => cmd_remove_key(&fingerprint),
        Some(Command::ListKeys) => cmd_list_keys(),
        Some(Command::ListCharacters) => cmd_list_characters(),
        Some(Command::PairQr {
            host,
            as_name,
            name,
            host_key,
            invert,
            uri_only,
        }) => cmd_pair_qr(host, port, as_name, name, host_key, invert, uri_only),
        Some(Command::Authority { command: AuthorityCommand::Check { data, rc, json } }) => {
            cmd_authority_check(data, rc, json, config_root, &mount)
        }
        Some(Command::Authority { command: AuthorityCommand::Seed { data, rc } }) => {
            cmd_authority_seed(data, rc, config_root, &mount)
        }
        Some(Command::Rc { command: RcCommand::Reseed { force, diff, dir } }) => {
            if diff {
                return cmd_rc_diff(dir, config_root, &mount);
            }
            cmd_rc_reseed(force, dir, config_root, &mount)
        }
        Some(Command::Skills { command: SkillsCommand::Reseed { force, diff, dir } }) => {
            if diff {
                return cmd_skills_diff(dir, config_root, &mount);
            }
            cmd_skills_reseed(force, dir, config_root, &mount)
        }
        Some(Command::Kj(args)) => cmd_kj(args, config_root, &mount, rw_mount).await,
    }
}

/// The default `kernel.db` path — same default the running server's own
/// bootstrap uses (`kaijutsu_server::rpc::kernel_data_dir`), so `add-key
/// --as` and `list-characters` resolve a name against the exact file a live
/// server would.
fn default_kernel_db_path() -> PathBuf {
    kernel_data_dir().join("kernel.db")
}

/// Resolve the mount registry the path flags describe: `--config-root`
/// (falling back to the XDG default), then `<config-root>/mounts.toml`, then
/// `--mount` flags, each beating the last.
fn into_mounts(config_root: Option<PathBuf>, mount: &[String]) -> Result<ConfigMounts, String> {
    let mut mounts = ConfigMounts::new(config_root.unwrap_or_else(ConfigMounts::default_root));
    mounts.load_declarations()?;
    for arg in mount {
        mounts.set_from_arg(arg)?;
    }
    Ok(mounts)
}

async fn run_server(
    port: u16,
    config_root: Option<PathBuf>,
    mount: Vec<String>,
    rw_mount: Vec<PathBuf>,
    mode: KernelMode,
    confinement: kaijutsu_confinement::ConfinementHandle,
) -> ExitCode {
    // Resolve config mounts before announcing startup.
    let mounts = match into_mounts(config_root, &mount) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("config mounts: {e}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!("Starting kaijutsu server on SSH port {}...", port);
    let mut config = SshServerConfig::production(port);
    config.rw_mounts = match mounts.rw_mounts_with(&rw_mount) {
        Ok(rw) => rw,
        Err(e) => {
            eprintln!("config mounts: {e}");
            return ExitCode::FAILURE;
        }
    };
    config.config_mounts = mounts;
    config.mode = mode;
    config.confinement = confinement;
    let server = SshServer::new(config);

    if let Err(e) = server.run().await {
        tracing::error!("Server error: {}", e);
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

/// Print how the installed rc tree differs from the embedded defaults.
/// Resolving the root only reads `mounts.toml`; nothing is created.
fn cmd_rc_diff(dir: Option<PathBuf>, config_root: Option<PathBuf>, mount: &[String]) -> ExitCode {
    let root = match dir {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::RC_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match kaijutsu_kernel::seed_scripts::diff_rc_tree(&root) {
        Ok(r) => {
            print!("{}", render_rc_diff(&root, &r));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rc reseed --diff of {} failed: {e}", root.display());
            ExitCode::FAILURE
        }
    }
}

fn render_rc_diff(root: &std::path::Path, r: &kaijutsu_kernel::seed_scripts::RcDiffReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "rc diff: installed {} against shipped defaults (installed is the old side)", root.display());
    if !r.root_exists {
        let _ = writeln!(
            out,
            "the rc root does not exist; all {} shipped path(s) are missing, and a plain `rc reseed` would install them",
            r.missing.len()
        );
        return out;
    }
    let _ = writeln!(
        out,
        "A two-way diff does not show which side changed. Nothing is merged and nothing was written.\n"
    );
    let _ = writeln!(
        out,
        "summary: {} missing, {} absent on purpose, {} differ, {} kept differ, {} type change(s), {} local-only, {} protected, {} unchanged",
        r.missing.len(), r.absent_kept.len(), r.differs.len(), r.kept_differs.len(),
        r.type_changes.len(), r.local_only.len(), r.protected.len(), r.unchanged
    );
    let files = |out: &mut String, title: &str, list: &[kaijutsu_kernel::seed_scripts::RcDiffFile]| {
        if list.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n== {title} ({}) ==", list.len());
        for f in list {
            let _ = writeln!(out, "\n# {}", f.path);
            let _ = write!(out, "{}", f.diff);
        }
    };
    let names = |out: &mut String, title: &str, list: &[String]| {
        if list.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n== {title} ({}) ==", list.len());
        for p in list {
            let _ = writeln!(out, "  {p}");
        }
    };
    files(&mut out, "shipped, missing from the install", &r.missing);
    names(&mut out, "intentionally absent (.keep beside it; informational)", &r.absent_kept);
    files(&mut out, "differs", &r.differs);
    files(&mut out, "kept divergence (.keep beside it; informational, kept on purpose)", &r.kept_differs);
    if !r.type_changes.is_empty() {
        let _ = writeln!(out, "\n== type or symlink changes ({}) ==", r.type_changes.len());
        for t in &r.type_changes {
            let kept = if t.kept { " [.keep present]" } else { "" };
            let _ = writeln!(out, "  {}{kept}\n    shipped:   {}\n    installed: {}", t.path, t.shipped, t.installed);
        }
    }
    names(&mut out, "local-only (retained; reseed never touches these)", &r.local_only);
    names(&mut out, "character authority (status only; contents never shown)", &r.protected);
    let _ = writeln!(
        out,
        "\nFor reference, `rc reseed --force` would overwrite the differing files and restore the missing ones; \
         paths with a .keep file are skipped."
    );
    out
}

/// Write embedded rc scripts into the rc tree (no kernel boot required).
fn cmd_authority_check(
    data: Option<PathBuf>,
    rc: Option<PathBuf>,
    json: bool,
    config_root: Option<PathBuf>,
    mount: &[String],
) -> ExitCode {
    let data_dir = data.unwrap_or_else(kernel_data_dir);
    let rc_root = match rc {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::RC_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let report = match kaijutsu_server::authority_cli::check_authority(&data_dir, &rc_root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("authority check: {e}");
            return ExitCode::FAILURE;
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report).expect("serialize authority report"));
    } else {
        for ch in &report.characters {
            let suffix = ch.error.as_deref().map(|e| format!(" — {e}")).unwrap_or_default();
            println!("{} ({}){suffix}", ch.name, ch.status);
            for ctx in &ch.contexts {
                let label = ctx.label.as_deref().unwrap_or(&ctx.context_id[..8.min(ctx.context_id.len())]);
                if !ctx.cut_by_ceiling.is_empty() || !ctx.missing_from_stored.is_empty() {
                    println!(
                        "  context {label} [{}]: cut=[{}] missing=[{}]",
                        ctx.placement,
                        ctx.cut_by_ceiling.join(", "),
                        ctx.missing_from_stored.join(", ")
                    );
                }
            }
        }
    }
    if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn cmd_authority_seed(
    data: Option<PathBuf>,
    rc: Option<PathBuf>,
    config_root: Option<PathBuf>,
    mount: &[String],
) -> ExitCode {
    let data_dir = data.unwrap_or_else(kernel_data_dir);
    let rc_root = match rc {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::RC_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let report = match kaijutsu_server::authority_cli::seed_authority(&data_dir, &rc_root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("authority seed: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "written: {}  skipped: {}  refused(latched): {}  missing-template: {}",
        report.written.len(),
        report.skipped_existing.len(),
        report.refused_latched_missing.len(),
        report.missing_template.len(),
    );
    for name in &report.written {
        println!("  wrote rc/{name}/authority.toml");
    }
    for name in &report.refused_latched_missing {
        eprintln!("  REFUSED rc/{name}/authority.toml: character is already latched; restore the file manually");
    }
    for name in &report.missing_template {
        eprintln!("  MISSING TEMPLATE rc/{name}/authority.toml: author this host file before starting a context");
    }
    if report.refused_latched_missing.is_empty() && report.missing_template.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_rc_reseed(
    force: bool,
    dir: Option<PathBuf>,
    config_root: Option<PathBuf>,
    mount: &[String],
) -> ExitCode {
    // Without `--dir`, reseed the rc tree resolved from `--config-root`/`--mount`.
    let root = match dir {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::RC_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match kaijutsu_kernel::seed_scripts::reseed_rc_files(&root, force) {
        Ok(r) => {
            println!(
                "{}: {} written, {} replaced, {} unchanged",
                root.display(),
                r.written,
                r.replaced,
                r.unchanged
            );
            // List every diverged path so an unexpected checkout mount is obvious.
            if !r.diverged.is_empty() {
                println!(
                    "\n{} file(s) differ from their defaults and were left alone:",
                    r.diverged.len()
                );
                for path in &r.diverged {
                    println!("  {path}");
                }
                println!(
                    "\nPass --force to overwrite them with the embedded defaults. To keep \
                     one through --force, create <path>.keep beside it."
                );
            }
            if !r.kept.is_empty() {
                println!(
                    "\n{} file(s) have a .keep file and were left as they are:",
                    r.kept.len()
                );
                for path in &r.kept {
                    println!("  {path}");
                }
            }
            match kaijutsu_kernel::seed_scripts::diff_rc_tree(&root) {
                Ok(tree) if !tree.local_only.is_empty() => {
                    println!("\n{} file(s) are not shipped by this build and were left alone:", tree.local_only.len());
                    for path in &tree.local_only {
                        println!("  {path}");
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("cannot list the files this build does not ship in {}: {e}", root.display());
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rc reseed into {} failed: {e}", root.display());
            ExitCode::FAILURE
        }
    }
}

/// Print how the installed skills tree differs from the embedded defaults.
/// Resolving the root only reads `mounts.toml`; nothing is created.
fn cmd_skills_diff(dir: Option<PathBuf>, config_root: Option<PathBuf>, mount: &[String]) -> ExitCode {
    let root = match dir {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::SKILLS_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match kaijutsu_kernel::seed_skills::diff_skills_tree(&root) {
        Ok(r) => {
            print!("{}", render_skills_diff(&root, &r));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("skills reseed --diff of {} failed: {e}", root.display());
            ExitCode::FAILURE
        }
    }
}

fn render_skills_diff(
    root: &std::path::Path,
    r: &kaijutsu_kernel::seed_skills::SkillsDiffReport,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "skills diff: installed {} against shipped defaults (installed is the old side)", root.display());
    if !r.root_exists {
        let _ = writeln!(
            out,
            "the skills root does not exist; all {} shipped path(s) are missing, and a plain `skills reseed` would install them",
            r.missing.len()
        );
        return out;
    }
    let _ = writeln!(
        out,
        "A two-way diff does not show which side changed. Nothing is merged and nothing was written.\n"
    );
    let _ = writeln!(
        out,
        "summary: {} missing, {} absent on purpose, {} differ, {} kept differ, {} type change(s), {} local-only, {} unchanged",
        r.missing.len(), r.absent_kept.len(), r.differs.len(), r.kept_differs.len(),
        r.type_changes.len(), r.local_only.len(), r.unchanged
    );
    let files = |out: &mut String, title: &str, list: &[kaijutsu_kernel::seed_skills::SkillsDiffFile]| {
        if list.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n== {title} ({}) ==", list.len());
        for f in list {
            let _ = writeln!(out, "\n# {}", f.path);
            let _ = write!(out, "{}", f.diff);
        }
    };
    let names = |out: &mut String, title: &str, list: &[String]| {
        if list.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n== {title} ({}) ==", list.len());
        for p in list {
            let _ = writeln!(out, "  {p}");
        }
    };
    files(&mut out, "shipped, missing from the install", &r.missing);
    names(&mut out, "intentionally absent (.keep beside it; informational)", &r.absent_kept);
    files(&mut out, "differs", &r.differs);
    files(&mut out, "kept divergence (.keep beside it; informational, kept on purpose)", &r.kept_differs);
    if !r.type_changes.is_empty() {
        let _ = writeln!(out, "\n== type or symlink changes ({}) ==", r.type_changes.len());
        for t in &r.type_changes {
            let kept = if t.kept { " [.keep present]" } else { "" };
            let _ = writeln!(out, "  {}{kept}\n    shipped:   {}\n    installed: {}", t.path, t.shipped, t.installed);
        }
    }
    names(&mut out, "local-only (retained; reseed never touches these)", &r.local_only);
    let _ = writeln!(
        out,
        "\nFor reference, `skills reseed --force` would overwrite the differing files and restore the \
         missing ones; paths with a .keep file are skipped."
    );
    out
}

/// Write embedded skill Markdown into the skills tree (no kernel boot required).
fn cmd_skills_reseed(
    force: bool,
    dir: Option<PathBuf>,
    config_root: Option<PathBuf>,
    mount: &[String],
) -> ExitCode {
    let root = match dir {
        Some(dir) => dir,
        None => match into_mounts(config_root, mount) {
            Ok(mounts) => mounts.host_dir(kaijutsu_types::paths::SKILLS_ROOT),
            Err(e) => {
                eprintln!("config mounts: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match kaijutsu_kernel::seed_skills::reseed_skills_files(&root, force) {
        Ok(r) => {
            println!(
                "{}: {} written, {} replaced, {} unchanged",
                root.display(),
                r.written,
                r.replaced,
                r.unchanged
            );
            if !r.diverged.is_empty() {
                println!(
                    "\n{} file(s) differ from their defaults and were left alone:",
                    r.diverged.len()
                );
                for path in &r.diverged {
                    println!("  {path}");
                }
                println!(
                    "\nPass --force to overwrite them with the embedded defaults. To keep \
                     one through --force, create <path>.keep beside it."
                );
            }
            if !r.kept.is_empty() {
                println!(
                    "\n{} file(s) have a .keep file and were left as they are:",
                    r.kept.len()
                );
                for path in &r.kept {
                    println!("  {path}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("skills reseed into {} failed: {e}", root.display());
            ExitCode::FAILURE
        }
    }
}

const INIT_USAGE: &str = "Usage: kaijutsu-server init --as <name> --key <pubkey-file>";

/// Create the kernel's root character and bind its key
/// (`kaijutsu_server::init`). Run with the service stopped.
fn cmd_init(
    as_name: Option<String>,
    key: Option<String>,
    config_root: Option<PathBuf>,
    mount: &[String],
) -> ExitCode {
    let (name, key_file) = match (as_name, key) {
        (Some(name), Some(key_file)) => (name, key_file),
        _ => {
            eprintln!("{INIT_USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let key_path: PathBuf = shellexpand::tilde(&key_file).as_ref().into();
    let key_data = match std::fs::read_to_string(&key_path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Failed to read {}: {e}", key_path.display());
            return ExitCode::FAILURE;
        }
    };
    let key = match ssh_key::PublicKey::from_openssh(key_data.trim()) {
        Ok(key) => key,
        Err(e) => {
            eprintln!("Failed to parse public key {}: {e}", key_path.display());
            return ExitCode::FAILURE;
        }
    };
    let comment = extract_comment(key_data.trim());

    let mounts = match into_mounts(config_root, mount) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("init: config mounts: {e}");
            return ExitCode::FAILURE;
        }
    };
    let kernel_db_path = default_kernel_db_path();
    let kernel_db = match KernelDb::open(&kernel_db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open {}: {e}", kernel_db_path.display());
            return ExitCode::FAILURE;
        }
    };
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {e}");
            return ExitCode::FAILURE;
        }
    };

    match kaijutsu_server::init::init_root(&kernel_db, &auth_db, &name, &key, comment.as_deref()) {
        Ok(report) => {
            let states = match kernel_db.list_character_authority_states() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("init: failed to read character authority state: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let latched = states.iter().any(|s| s.name == name && s.authority_latched);
            let rc_root = mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
            if latched {
                let service = kaijutsu_kernel::authority::AuthorityService::with_root(&rc_root);
                if matches!(service.load(&name), Ok(None)) {
                    eprintln!(
                        "init: rc/{name}/authority.toml is missing and '{name}' is already latched; refusing to reseed it — restore the file manually"
                    );
                    return ExitCode::FAILURE;
                }
            } else if let Some(person_body) = kaijutsu_kernel::authority_seed::authority_template("person") {
                // On a fresh rc tree, seed the rc scripts before writing
                // host-only authority.toml so the tree does not look non-empty
                // and skip rc seeding on the first server start.
                let rc_empty = !rc_root.exists()
                    || std::fs::read_dir(&rc_root)
                        .map(|mut it| it.next().is_none())
                        .unwrap_or(false);
                if rc_empty
                    && let Err(e) = kaijutsu_kernel::seed_scripts::ensure_rc_seed_files(&rc_root)
                {
                    eprintln!("init: failed to seed rc scripts under {}: {e}", rc_root.display());
                    return ExitCode::FAILURE;
                }
                if let Err(e) = kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, &name, person_body) {
                    eprintln!("init: failed to seed rc/{name}/authority.toml: {e}");
                    return ExitCode::FAILURE;
                }
            }
            let character = if report.changed_character { "is now" } else { "was already" };
            let key = if report.bound_key { "bound" } else { "was already bound" };
            let role = kaijutsu_server::auth_db::KeyRole::Unknown;
            println!(
                "{name} ({}) {character} the root character; key {} {key} to it.\n\
                 {}\n\
                 Start the server; it creates the root context '{name}'.",
                report.character.principal_id.short(),
                report.fingerprint,
                effective_rights(&name, Some(true), role),
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("init: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Bind a public key to an existing character (`docs/character.md`).
fn cmd_add_key(
    key_file: String, character: String, rebind: bool, role: Option<KeyRole>, given_fingerprint: Option<String>,
) -> ExitCode {
    // Expand path (handle ~)
    let key_path: PathBuf = shellexpand::tilde(&key_file).as_ref().into();

    // Read and parse the key
    let key_data = match std::fs::read_to_string(&key_path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Failed to read {}: {}", key_path.display(), e);
            return ExitCode::FAILURE;
        }
    };

    let key = match ssh_key::PublicKey::from_openssh(key_data.trim()) {
        Ok(key) => key,
        Err(e) => {
            eprintln!("Failed to parse public key: {}", e);
            return ExitCode::FAILURE;
        }
    };

    let comment = extract_comment(key_data.trim());

    // Open read-only so this works alongside a live server without lock contention.
    let kernel_db_path = default_kernel_db_path();
    let kdb = match KernelDb::open_read_only(&kernel_db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!(
                "Failed to open {} read-only: {e}\n\
                 (run `kaijutsu-server init --as <name> --key <pubkey-file>` first)",
                kernel_db_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let character = match kdb.get_character_by_name(&character) {
        Ok(Some(row)) => row,
        Ok(None) => {
            eprintln!(
                "No character named '{}' — `kaijutsu-server list-characters` to see who exists",
                character
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("Failed to read {}: {e}", kernel_db_path.display());
            return ExitCode::FAILURE;
        }
    };

    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    // Every refusal below happens before auth.db is opened for a write.
    if let Err(message) = check_enrollment(&character, role, given_fingerprint.as_deref(), &fingerprint, &key_file) {
        eprintln!("{message}");
        return ExitCode::FAILURE;
    }

    // Open auth.db for the write.
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };

    let existing = match auth_db.get_key(&fingerprint) {
        Ok(existing) => existing,
        Err(e) => {
            eprintln!("Database error: {}", e);
            return ExitCode::FAILURE;
        }
    };

    if let Some(existing) = existing {
        if !rebind {
            let current_name = kdb.get_character(existing.principal_id);
            let current_name = match current_name {
                Ok(Some(row)) => row.name,
                _ => existing.principal_id.short(),
            };
            eprintln!(
                "key {fingerprint} is bound to {current_name}; move it with --rebind"
            );
            return ExitCode::FAILURE;
        }
        match auth_db.rebind_key_with_role(
            character.principal_id,
            &key,
            comment.as_deref(),
            role.unwrap_or(KeyRole::Unknown),
        ) {
            Ok(fp) => {
                println!(
                    "Moved key {fp} to {} ({})\n{}",
                    character.name,
                    character.principal_id.short(),
                    effective_rights(&character.name, Some(character.root), role.unwrap_or(KeyRole::Unknown)),
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Failed to rebind key: {}", e);
                ExitCode::FAILURE
            }
        }
    } else {
        let added = match role {
            Some(role) => auth_db.add_key_with_role(character.principal_id, &key, comment.as_deref(), role),
            None => auth_db.add_key(character.principal_id, &key, comment.as_deref()),
        };
        match added {
            Ok(fp) => {
                println!(
                    "Bound key {fp} to {} ({})\n{}",
                    character.name,
                    character.principal_id.short(),
                    effective_rights(&character.name, Some(character.root), role.unwrap_or(KeyRole::Unknown)),
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Failed to add key: {}", e);
                ExitCode::FAILURE
            }
        }
    }
}

/// SSH gates provider access before RPC. Only a user key for a root
/// character can approve console assist on that character's console.
fn effective_rights(name: &str, root: Option<bool>, role: KeyRole) -> String {
    let binding = match root {
        Some(true) => format!(
            "Rights: signs in as '{name}', a root character, with its full SSH and RPC authority, including its root console."
        ),
        Some(false) => format!(
            "Rights: signs in as '{name}', which is not a root character, with that character's SSH and RPC authority."
        ),
        None => format!("Rights: signs in as '{name}' with that principal's SSH and RPC authority; kernel.db has no such character."),
    };
    let role_note = match (role, root) {
        (KeyRole::Kaishd, _) => return "Rights: role kaishd opens only kaijutsu-kaishd; no RPC, SFTP or shares.".into(),
        (KeyRole::User, Some(true)) => format!("Role user: may also approve console assist proposals on {name}'s root console."),
        (KeyRole::User, _) => format!(
            "Role user: console assist approval applies only to a root character's own console, so it adds nothing here."
        ),
        (KeyRole::Agent, _) => {
            "Role agent: approves no console assist proposals; may open ui, control (when enrolled), sftp, and share.".to_string()
        }
        (KeyRole::Device, _) => {
            "Role device: may open ui, xr, and control (when enrolled); approves no console assist proposals.".to_string()
        }
        (KeyRole::Audio, _) => {
            return "Rights: role audio opens only kaijutsu-audio; no console, control, ui, sftp, or shares.".into();
        }
        (KeyRole::Video, _) => {
            return "Rights: role video opens only kaijutsu-video; no console, control, ui, sftp, or shares.".into();
        }
        (KeyRole::Unknown, Some(true)) => {
            "Role unknown: approves no console assist proposals, but the key is still a full key for this root character.".to_string()
        }
        (KeyRole::Unknown, _) => "Role unknown: approves no console assist proposals.".to_string(),
    };
    format!("{binding}\n{role_note}")
}

/// The one-line form of [`effective_rights`] for the `list-keys` table.
/// `enrolled_to` names the person an enrolled agent key works for.
fn rights_summary(root: Option<bool>, role: KeyRole, enrolled_to: Option<&str>) -> String {
    let base = match (root, role) {
        (_, KeyRole::Kaishd) => return "execution provider only".into(),
        (_, KeyRole::Audio) => return "audio rig only".into(),
        (_, KeyRole::Video) => return "video rig only".into(),
        (Some(true), KeyRole::User) => "root; console assist",
        (Some(true), _) => "root; no assist",
        (Some(false), _) => "non-root; no assist",
        (None, _) => "no character; no assist",
    };
    match enrolled_to {
        Some(owner) => format!("{base}; enrolled to {owner} (own seat only)"),
        None => format!("{base}; not enrolled"),
    }
}

/// Enroll an agent key to a person, offline. Every claim is checked against
/// the key and `kernel.db` before the one write, and a failed check changes
/// nothing.
fn cmd_enroll_agent_key(fingerprint: &str, as_name: &str, owner_name: &str) -> ExitCode {
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };
    let Some(record) = (match auth_db.get_key(fingerprint) {
        Ok(record) => record,
        Err(e) => {
            eprintln!("Database error: {}", e);
            return ExitCode::FAILURE;
        }
    }) else {
        eprintln!("no key has fingerprint {fingerprint} — `kaijutsu-server list-keys` to see them");
        return ExitCode::FAILURE;
    };
    let kdb = match KernelDb::open_read_only(default_kernel_db_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("could not read kernel.db to confirm the names ({e}). Nothing was changed.");
            return ExitCode::FAILURE;
        }
    };
    let character = |name: &str| kdb.get_character_by_name(name).ok().flatten().filter(|row| row.retired_at.is_none());
    let Some(agent) = character(as_name) else {
        eprintln!("no live character named '{as_name}' — `kaijutsu-server list-characters` to see who exists. Nothing was changed.");
        return ExitCode::FAILURE;
    };
    if agent.principal_id != record.principal_id {
        eprintln!("key {fingerprint} is not bound to '{as_name}'. Nothing was changed.");
        return ExitCode::FAILURE;
    }
    if agent.root {
        eprintln!("'{as_name}' is a root character, a person; an agent enrollment is for a non-root agent's key. Nothing was changed.");
        return ExitCode::FAILURE;
    }
    let Some(owner) = character(owner_name).filter(|row| row.root) else {
        eprintln!("'{owner_name}' is not a live root character (a person). Nothing was changed.");
        return ExitCode::FAILURE;
    };
    match auth_db.enroll_agent_key(fingerprint, owner.principal_id) {
        Ok(_) => {
            println!(
                "Key {fingerprint} ({as_name}) is enrolled to {owner_name}.\n\
                 Rights: from {owner_name}'s root console it may start and end its own seat \
                 (session attach, context create as '{as_name}', character show '{as_name}', archive its own seat), and nothing else.\n\
                 It gains no role, no root authority and no ability to speak as {owner_name}. \
                 `kaijutsu-server revoke-agent-key '{fingerprint}'` ends it on the agent's next call."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}. Nothing was changed.");
            ExitCode::FAILURE
        }
    }
}

/// Revoke a key's enrollment, offline.
fn cmd_revoke_agent_key(fingerprint: &str) -> ExitCode {
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };
    match auth_db.revoke_agent_key(fingerprint) {
        Ok(true) => {
            println!("Key {fingerprint} is no longer enrolled. Its next call from a root console is refused.");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            eprintln!("key {fingerprint} is not enrolled — `kaijutsu-server list-keys` shows each key's enrollment. Nothing was changed.");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("Failed to revoke: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// The refusals `add-key` makes before it writes: a root principal needs an
/// explicit role, `--role user` needs the key's own fingerprint, and a given
/// fingerprint must equal the key file's.
fn check_enrollment(
    character: &kaijutsu_kernel::kernel_db::CharacterRow, role: Option<KeyRole>, given: Option<&str>, actual: &str,
    key_file: &str,
) -> Result<(), String> {
    if character.root && role.is_none() {
        return Err(format!(
            "'{}' is a root character: a key other than kaishd has that person's full SSH and RPC authority. \
             Nothing was changed. Choose the key's role explicitly with --role:\n  \
             user             a person's own key; may approve console assist proposals on the root console\n  \
             agent            a bridge or MCP seat key; opens ui, control (enrolled), sftp, share\n  \
             device           a headset or control-surface key; opens ui, xr, control (enrolled)\n  \
             audio            an audio rig daemon key; opens only kaijutsu-audio\n  \
             video            a video rig daemon key; opens only kaijutsu-video\n  \
             kaishd           execution provider only; no login or RPC\n  \
             unknown          unclassified; approves nothing, yet still a full key for this root character\n\
             The user role also needs --fingerprint, the key's own SHA256 fingerprint.",
            character.name
        ));
    }
    if let Some(given) = given
        && given != actual
    {
        return Err(format!(
            "--fingerprint {given} is not the fingerprint of {key_file}. Nothing was changed."
        ));
    }
    if role == Some(KeyRole::User) && given.is_none() {
        return Err(format!(
            "--role user needs --fingerprint <SHA256:...>, the fingerprint of {key_file} \
             (`ssh-keygen -lf '{key_file}'` prints it). Nothing was changed."
        ));
    }
    Ok(())
}

/// Set a bound key's role, offline. Refuses a fingerprint no key has; `user`
/// needs `--as` naming the character the key is bound to.
fn cmd_set_key_role(fingerprint: &str, role: KeyRole, as_name: Option<String>) -> ExitCode {
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };
    let record = match auth_db.get_key(fingerprint) {
        Ok(Some(record)) => record,
        Ok(None) => {
            eprintln!("no key has fingerprint {fingerprint} — `kaijutsu-server list-keys` to see them");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("Database error: {}", e);
            return ExitCode::FAILURE;
        }
    };
    if role == KeyRole::User && as_name.is_none() {
        eprintln!(
            "setting role user needs --as <name>, the character key {fingerprint} is bound to \
             (`kaijutsu-server list-keys` shows it). Nothing was changed."
        );
        return ExitCode::FAILURE;
    }
    let kdb = KernelDb::open_read_only(default_kernel_db_path()).ok();
    let bound = kdb.as_ref().and_then(|db| db.get_character(record.principal_id).ok().flatten());
    if let Some(name) = &as_name {
        match &bound {
            Some(row) if &row.name == name => {}
            Some(row) => {
                eprintln!("key {fingerprint} is bound to '{}', not '{name}'. Nothing was changed.", row.name);
                return ExitCode::FAILURE;
            }
            None => {
                eprintln!(
                    "could not confirm '{name}': kernel.db has no character for key {fingerprint}'s principal. Nothing was changed."
                );
                return ExitCode::FAILURE;
            }
        }
    }
    match auth_db.set_key_role(fingerprint, role) {
        Ok(true) => {
            let name = bound.as_ref().map(|row| row.name.clone()).unwrap_or_else(|| record.principal_id.short());
            println!(
                "Key {fingerprint} is now role {}\n{}",
                role.as_str(),
                effective_rights(&name, bound.as_ref().map(|row| row.root), role)
            );
            ExitCode::SUCCESS
        }
        Ok(false) => {
            eprintln!("no key has fingerprint {fingerprint} — `kaijutsu-server list-keys` to see them");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("Failed to set key role: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// List every bound fingerprint. Resolves each principal to its character's
/// name when `kernel.db` is reachable; falls back to the id's short form
/// otherwise (a stopped service, or a wiped kernel — `docs/character.md`,
/// "A kernel wipe orphans every binding").
fn cmd_remove_key(fingerprint: &str) -> ExitCode {
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };
    let record = match auth_db.get_key(fingerprint) {
        Ok(Some(record)) => record,
        Ok(None) => {
            eprintln!("no key has fingerprint {fingerprint} — `kaijutsu-server list-keys` to see them. Nothing was changed.");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("Database error: {}", e);
            return ExitCode::FAILURE;
        }
    };
    let kdb = KernelDb::open_read_only(default_kernel_db_path()).ok();
    let bound = kdb.as_ref().and_then(|db| db.get_character(record.principal_id).ok().flatten());
    let name = bound.as_ref().map(|row| row.name.clone()).unwrap_or_else(|| record.principal_id.short());
    // Counted before the delete: whether another user key still speaks for a root.
    let other_user_keys = match auth_db.list_all_keys() {
        Ok(keys) => keys
            .iter()
            .filter(|key| key.fingerprint != fingerprint && key.principal_id == record.principal_id && key.role == KeyRole::User)
            .count(),
        Err(e) => {
            eprintln!("Failed to list keys: {}", e);
            return ExitCode::FAILURE;
        }
    };
    match auth_db.remove_key(fingerprint) {
        Ok(true) => {
            println!(
                "Removed key {fingerprint}\n  character: {name}\n  role: {}\n  comment: {}",
                record.role.as_str(),
                record.comment.as_deref().unwrap_or("")
            );
            if record.role == KeyRole::User && other_user_keys == 0 && bound.as_ref().is_some_and(|row| row.root) {
                eprintln!(
                    "warning: that was the last user key of root character '{name}'; no key can now approve its console assist. \
                     `kaijutsu-server set-key-role '<fingerprint>' user --as '{name}'` promotes another key."
                );
            }
            ExitCode::SUCCESS
        }
        Ok(false) => {
            eprintln!("no key has fingerprint {fingerprint} — `kaijutsu-server list-keys` to see them. Nothing was changed.");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("Failed to remove key: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn cmd_list_keys() -> ExitCode {
    let auth_db = match AuthDb::open(AuthDb::default_path()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open auth database: {}", e);
            return ExitCode::FAILURE;
        }
    };

    let keys = match auth_db.list_all_keys() {
        Ok(keys) => keys,
        Err(e) => {
            eprintln!("Failed to list keys: {}", e);
            return ExitCode::FAILURE;
        }
    };

    if keys.is_empty() {
        println!(
            "No keys found. Add one with: kaijutsu-server add-key <pubkey> --as <character>"
        );
        return ExitCode::SUCCESS;
    }

    let kdb = KernelDb::open_read_only(default_kernel_db_path()).ok();
    let row_for = |id: kaijutsu_types::PrincipalId| {
        kdb.as_ref().and_then(|db| db.get_character(id).ok().flatten())
    };

    println!(
        "{:<16} {:<12} {:<16} {:<48} {:<60} COMMENT",
        "CHARACTER", "TYPE", "ROLE", "FINGERPRINT", "RIGHTS"
    );
    println!("{}", "-".repeat(168));

    for key in keys {
        let comment = key.comment.as_deref().unwrap_or("");
        let row = row_for(key.principal_id);
        // A live enrollment: stored, and still for the principal the key is bound to.
        let enrolled_to = match auth_db.enrolled_owner(&key.fingerprint, key.principal_id) {
            Ok(Some(owner)) => Some(row_for(owner).map(|row| row.name).unwrap_or_else(|| owner.short())),
            Ok(None) => None,
            Err(e) => {
                eprintln!("Failed to read the enrollment of {}: {}", key.fingerprint, e);
                return ExitCode::FAILURE;
            }
        };
        println!(
            "{:<16} {:<12} {:<16} {:<48} {:<60} {}",
            row.as_ref().map(|row| row.name.clone()).unwrap_or_else(|| key.principal_id.short()),
            key.key_type,
            key.role.as_str(),
            key.fingerprint,
            rights_summary(row.as_ref().map(|row| row.root), key.role, enrolled_to.as_deref()),
            comment
        );
    }
    println!(
        "\nExcept for provider-only kaishd keys, each key has its character's full SSH and RPC authority. \
         RIGHTS names what the role adds: console assist approval, for role user on a root character, \
         and whether an agent key is enrolled to a person for its own seat."
    );

    ExitCode::SUCCESS
}

/// List characters from `kernel.db`, read-only. The lockout-recovery path:
/// reaches no network, needs no authentication, and works with the service
/// stopped (`docs/character.md`, "Lockout recovery is why the CLI lists
/// characters").
fn cmd_list_characters() -> ExitCode {
    let path = default_kernel_db_path();
    let db = match KernelDb::open_read_only(&path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!(
                "Failed to open {} read-only: {e}\n\
                 (run `kaijutsu-server init --as <name> --key <pubkey-file>` first)",
                path.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let characters = match db.list_characters(true) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to list characters: {}", e);
            return ExitCode::FAILURE;
        }
    };

    if characters.is_empty() {
        println!("No characters found — this kernel.db was never bootstrapped.");
        return ExitCode::SUCCESS;
    }

    println!("{:<20} {:<34} STATUS", "NAME", "PRINCIPAL ID");
    println!("{}", "-".repeat(64));
    for c in characters {
        let status = if c.retired_at.is_some() { "retired" } else { "live" };
        println!("{:<20} {:<34} {}", c.name, c.principal_id.to_hex(), status);
    }

    ExitCode::SUCCESS
}

/// Set up the human console and model characters (`kaijutsu_server::bootstrap`).
async fn cmd_bootstrap(
    args: BootstrapArgs,
    config_root: Option<PathBuf>,
    mount: &[String],
    rw_mount: Vec<PathBuf>,
) -> ExitCode {
    match bootstrap_options(args) {
        Ok(opts) => {
            let mut config = SshServerConfig::production(DEFAULT_SSH_PORT);
            config.config_mounts = match into_mounts(config_root, mount) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("config mounts: {e}");
                    return ExitCode::FAILURE;
                }
            };
            config.rw_mounts = match config.config_mounts.rw_mounts_with(&rw_mount) {
                Ok(rw) => rw,
                Err(e) => {
                    eprintln!("config mounts: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match kaijutsu_server::bootstrap::bootstrap(&config, &opts).await {
                Ok(report) => {
                    for line in &report.ran {
                        println!("ran: {line}");
                    }
                    for note in &report.notes {
                        println!("{note}");
                    }
                    println!("Start the server and connect as {}; the console is where to begin.", opts.root);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("bootstrap: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("bootstrap: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Resolve the flags and the environment into what to set up.
fn bootstrap_options(args: BootstrapArgs) -> Result<kaijutsu_server::bootstrap::BootstrapOptions, String> {
    use kaijutsu_server::bootstrap::{BackendChoice, BootstrapOptions, detect_backends};

    let root = args.as_name.unwrap_or_else(|| "console".to_string());
    let key_path: PathBuf = shellexpand::tilde(&args.key).as_ref().into();
    let key_data = std::fs::read_to_string(&key_path)
        .map_err(|e| format!("read {}: {e}; name your public key with --key <file>", key_path.display()))?;
    let root_key = ssh_key::PublicKey::from_openssh(key_data.trim())
        .map_err(|e| format!("parse the public key {}: {e}", key_path.display()))?;

    let backends = match args.backend {
        Some(kind) => {
            let mut backend = BackendChoice::provider(&kind)
                .ok_or_else(|| format!("--backend takes anthropic or deepseek, not '{kind}'"))?;
            if let Some(model) = args.model {
                backend.model = model;
            }
            if let Some(file) = args.api_key_file {
                backend.api_key_file = Some(file);
            }
            vec![backend]
        }
        None if args.no_model => Vec::new(),
        None => {
            let mut found = detect_backends(
                |var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()),
                |file| PathBuf::from(shellexpand::tilde(file).as_ref()).is_file(),
            );
            match (args.model, found.first_mut()) {
                (Some(model), Some(first)) => first.model = model,
                (Some(model), None) => {
                    return Err(format!(
                        "--model {model} needs a provider, and no key was found; name one with --backend"
                    ));
                }
                (None, _) => {}
            }
            found
        }
    };

    Ok(BootstrapOptions {
        root,
        root_key,
        key_comment: extract_comment(key_data.trim()),
        backends,
    })
}

/// Run one `kj` verb against a stopped kernel.
async fn cmd_kj(
    args: KjCliArgs,
    config_root: Option<PathBuf>,
    mount: &[String],
    rw_mount: Vec<PathBuf>,
) -> ExitCode {
    let config_mounts = match into_mounts(config_root, mount) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("config mounts: {e}");
            return ExitCode::FAILURE;
        }
    };
    let rw_mounts = match config_mounts.rw_mounts_with(&rw_mount) {
        Ok(rw) => rw,
        Err(e) => {
            eprintln!("config mounts: {e}");
            return ExitCode::FAILURE;
        }
    };
    run_kj(KjRunArgs {
        config_dir: None,
        config_mounts,
        data_dir: None,
        rw_mounts,
        as_character: args.as_character,
        context: args.context,
        json: args.json,
        argv: args.argv,
    })
    .await
}

/// Extract comment from an OpenSSH public key line
fn extract_comment(line: &str) -> Option<String> {
    let parts: Vec<&str> = line.splitn(3, ' ').collect();
    if parts.len() >= 3 {
        Some(parts[2].to_string())
    } else {
        None
    }
}

fn cmd_pair_qr(
    host: String,
    port: u16,
    as_name: String,
    name: Option<String>,
    host_key: Option<PathBuf>,
    invert: bool,
    uri_only: bool,
) -> ExitCode {
    let key_path = host_key.unwrap_or_else(kaijutsu_server::KeySource::default_path);
    let key_data = match std::fs::read_to_string(&key_path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!(
                "pair-qr: cannot read server host key at {}: {e}\n  start kaijutsu-server once or pass --host-key <file>",
                key_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let private_key = match russh::keys::PrivateKey::from_openssh(&key_data) {
        Ok(k) => k,
        Err(e) => {
            eprintln!(
                "pair-qr: invalid OpenSSH host key at {}: {e}",
                key_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let fingerprint = private_key.public_key().fingerprint(HashAlg::Sha256).to_string();

    let uri = match kaijutsu_server::pair_qr::build_pair_uri(&kaijutsu_server::pair_qr::PairUriParams {
        host: &host,
        port,
        user: &as_name,
        fingerprint: Some(&fingerprint),
        name: name.as_deref(),
    }) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("pair-qr: {e}");
            return ExitCode::FAILURE;
        }
    };

    if uri_only {
        println!("{uri}");
        return ExitCode::SUCCESS;
    }

    match kaijutsu_server::pair_qr::render_terminal_qr(&uri, invert) {
        Ok(qr) => {
            print!("{qr}");
            println!("\nURI:         {uri}");
            println!("Host key:    {fingerprint}");
            println!("Enroll step: on the mobile app, copy its public key and bind it with `kaijutsu-server add-key '<file>' --as '{as_name}'`; a root character also needs --role, see `kaijutsu-server add-key --help`");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("pair-qr: {e}");
            ExitCode::FAILURE
        }
    }
}
