//! kjc: run one `kj` verb or one shell command against a running kernel,
//! print what it returned, and exit with its exit code.
//!
//! ```text
//! kjc kj block list --tail '3'
//! kjc --session 'deploy' sh 'echo "two words" && pwd'
//! kjc --context 'verify' kj whoami
//! ```
//!
//! kjc is a portal into the kernel, like a remote shell: a command runs in
//! the kaijutsu context's working directory, never the caller's. With no
//! `--context` it binds an agent session (`kj session attach --agent kjc`),
//! `kjc` unless `--session` names another, so every call lands in one
//! context that the `kjc` character performs and `gate.toml` can address as
//! `[character.kjc]`. `--context` runs in an existing context instead.
//!
//! Both run as the principal the SSH key binds, through the same RPCs every
//! client uses: `executeKj` for a verb, and a shell submission followed by
//! `kj wait --operation` for a command, so the kernel does the waiting.

use std::process::ExitCode;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use kaijutsu_client::{ActorHandle, AttachError, KeyArgs, SessionAttach, SshConfig, spawn_actor};
use kaijutsu_types::{BlockFilter, BlockKind, ContextId, Status};

#[derive(Parser)]
#[command(name = "kjc", about = "Run one kj verb or shell command against a running kernel")]
struct Cli {
    /// SSH host.
    #[arg(long, default_value = "localhost")]
    host: String,

    /// SSH port.
    #[arg(long, default_value_t = 2222)]
    port: u16,

    /// Skip known_hosts verification (testing only).
    #[arg(long)]
    insecure: bool,

    #[command(flatten)]
    key: KeyArgs,

    /// Run in this existing context, by label, instead of a session.
    #[arg(long, short = 'c', env = "KJC_CONTEXT", conflicts_with = "session")]
    context: Option<String>,

    /// The session to bind; each name has its own context.
    #[arg(long, short = 's', env = "KJC_SESSION", default_value = AGENT)]
    session: String,

    /// The character that performs a new session context.
    #[arg(long, env = "KJC_CHARACTER", default_value = AGENT)]
    character: String,

    /// The root console a new session context answers to, by label. Needed
    /// only when the kernel has more than one.
    #[arg(long, env = "KAIJUTSU_PARENT")]
    parent: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one kj verb with separate arguments from the host shell.
    ///
    /// Quote each literal for your host shell: `kjc kj context info 'release notes'`.
    /// For a pipeline or other kaish syntax, use `kjc sh` instead.
    Kj {
        /// Place before the verb to print the RPC result's structured `.data` (null if absent).
        /// A `--json` after the verb goes to that command, if supported.
        /// `kjc kj --json character list` returns ids; `kjc kj --json character list --json` returns rows.
        #[arg(long)]
        json: bool,
        /// The verb followed by its arguments. Use --help after the verb for its usage.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        argv: Vec<String>,
    },
    /// Run one kaish command string in the context's working directory.
    Sh {
        /// Quote the whole line as one argument for your host shell. Inner quotes
        /// reach kaish: `kjc sh 'echo "two words" && pwd'`.
        code: String,
        /// Seconds to wait for the command before reporting it still running.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => { eprintln!("kjc: {e}"); return ExitCode::FAILURE; }
    };
    // Cap'n Proto RPC types are !Send, so the actor lives in a LocalSet,
    // dropped inside the runtime so SSH teardown still has a reactor
    // (`kaijutsu-acp`'s main explains the panic this avoids).
    let local = tokio::task::LocalSet::new();
    let result = runtime.block_on(async move {
        let result = local.run_until(run(cli)).await;
        drop(local);
        result
    });
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => { eprintln!("kjc: {e:#}"); ExitCode::FAILURE }
    }
}

// These hints are pasted into a POSIX host shell, not kaish.
fn host_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

// Once the host removes the quotes, a leading dash still looks like a flag.
fn host_option(flag: &str, value: &str) -> String {
    let separator = if value.starts_with('-') { "=" } else { " " };
    format!("{flag}{separator}{}", host_quote(value))
}

impl Cli {
    fn connection_hint(&self) -> String {
        let mut cmd = vec!["kjc".into(), host_option("--host", &self.host), format!("--port {}", self.port)];
        if self.insecure { cmd.push("--insecure".into()); }
        if let Some(key) = &self.key.key_file {
            cmd.push(host_option("--key-file", key.to_str().unwrap_or("<key-file>")));
        }
        if let Some(key) = &self.key.key_fingerprint {
            cmd.push(host_option("--key-fingerprint", key));
        }
        cmd.join(" ")
    }

    fn confirm_hint(&self, argv: &[String], json: bool) -> String {
        let mut cmd = vec![self.connection_hint()];
        if let Some(label) = &self.context {
            cmd.push(host_option("--context", label));
        } else {
            cmd.push(host_option("--session", &self.session));
            cmd.push(host_option("--character", &self.character));
            if let Some(parent) = &self.parent { cmd.push(host_option("--parent", parent)); }
        }
        cmd.push(if json { "kj --json" } else { "kj" }.into());
        let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
        cmd.extend(argv[..end].iter().map(|word| host_quote(word)));
        cmd.push("--confirm".into());
        cmd.extend(argv[end..].iter().map(|word| host_quote(word)));
        cmd.join(" ")
    }
}

async fn run(cli: Cli) -> Result<u8> {
    if let Command::Kj { argv, .. } = &cli.command
        && argv.first().is_some_and(|verb| verb.contains(char::is_whitespace))
    {
        bail!("the kj verb contains whitespace; pass separate arguments, e.g. `kjc kj context list`, \
            or pass one kaish string to `kjc sh 'kj context list'`");
    }
    let config = SshConfig {
        host: cli.host.clone(),
        port: cli.port,
        username: whoami::username(),
        key_source: cli.key.key_source()?,
        host_key_policy: kaijutsu_client::HostKeyPolicy::from_insecure(cli.insecure),
    };
    let actor = spawn_actor(config, None, "kjc".to_string(), true);
    connected(&actor, &cli.host, cli.port).await?;
    let context = match &cli.context {
        Some(label) => actor.resolve_context_label(label).await
            .with_context(|| format!("resolve context {label:?} on {}:{}", cli.host, cli.port))?
            .ok_or_else(|| anyhow!("no context labeled {label:?} on {}:{}; substitute a console label and character to create one:\n\
                {} --context '<console>' kj context create '<character>' {}",
                cli.host, cli.port, cli.connection_hint(), host_option("--name", label)))?
            .id,
        None => bind_session(&actor, &cli).await?,
    };
    match &cli.command {
        Command::Kj { argv, json } => run_kj(&actor, context, &cli, argv, *json).await,
        Command::Sh { code, timeout } => run_sh(&actor, context, code, *timeout).await,
    }
}

/// The agent name kjc binds sessions under, and the default session and
/// character.
const AGENT: &str = "kjc";

/// Bind `--session` from the root console and return its context. No
/// `--cwd`: the context keeps its own directory, whatever the caller's is.
async fn bind_session(actor: &ActorHandle, cli: &Cli) -> Result<ContextId> {
    let contexts = actor.list_contexts().await.context("list contexts")?;
    let parent = kaijutsu_client::choose_parent(cli.parent.as_deref(), &contexts).map_err(|e| anyhow!(e))?;
    let attach = SessionAttach { agent: AGENT, session: &cli.session, character: Some(&cli.character), ..Default::default() };
    match actor.attach_session(parent.context_id, &attach).await {
        Ok(attached) => Ok(attached.context_id),
        Err(AttachError::Refused(message)) if message.contains(&format!("no character named '{}'", cli.character)) => bail!(
            "{message}\nmake it once: {} {} kj character create {} --rc 'mcp'",
            cli.connection_hint(), host_option("--context", &parent.label), host_quote(&cli.character),
        ),
        Err(e) => Err(e.into()),
    }
}

/// Wait, bounded, for the actor to connect. Its reconnect loop retries a
/// failing handshake forever, so an unbounded wait would hang silently.
async fn connected(actor: &ActorHandle, host: &str, port: u16) -> Result<()> {
    use kaijutsu_client::ConnectionStatus;
    let mut status = actor.watch_status();
    let _ = actor.whoami().await;
    let settled = tokio::time::timeout(std::time::Duration::from_secs(15), status.wait_for(|s| {
        matches!(s, ConnectionStatus::Connected { .. } | ConnectionStatus::Terminal { .. })
    })).await;
    match actor.current_status() {
        ConnectionStatus::Connected { .. } => Ok(()),
        ConnectionStatus::Terminal { reason } => bail!("{host}:{port}: connection refused for good: {reason}"),
        other if settled.is_err() => bail!("{host}:{port}: not connected after 15 s ({other:?})"),
        other => bail!("{host}:{port}: connection ended in {other:?}"),
    }
}

async fn run_kj(actor: &ActorHandle, context: ContextId, cli: &Cli, argv: &[String], json: bool) -> Result<u8> {
    let result = actor.execute_kj(context, argv.to_vec()).await.context("execute kj")?;
    if let Some(latch) = result.latch {
        // The kernel's error and latch message both suggest a kaish re-run.
        let target = if latch.target.is_empty() { String::new() } else { format!(" on {}", host_quote(&latch.target)) };
        eprintln!("kjc: {}{target} is permanent and needs confirmation.\nTo confirm, run: {}",
            latch.command, cli.confirm_hint(argv, json));
        return Ok(2);
    }
    if !json {
        print!("{}", result.stdout);
    } else if result.exit_code == 0 {
        println!("{}", result.data.unwrap_or_default());
    } else if !result.stdout.is_empty() {
        eprint!("{}", result.stdout);
    }
    eprint!("{}", result.stderr);
    Ok(exit_byte(result.exit_code))
}

async fn run_sh(actor: &ActorHandle, context: ContextId, code: &str, timeout: u64) -> Result<u8> {
    let submission = actor.shell_submit(code, context, true).await.context("submit shell command")?;
    if let Some(refusal) = submission.refusal {
        eprintln!("kjc: not run: {refusal}");
        return Ok(3);
    }
    let waited = actor.execute_kj(context, vec![
        "wait".into(), "--operation".into(), submission.operation_id.clone(),
        "--timeout".into(), timeout.to_string(),
    ]).await.context("wait for the shell operation")?;
    let filter = BlockFilter {
        kinds: vec![BlockKind::ToolResult],
        statuses: vec![Status::Done, Status::Error],
        parent_id: Some(submission.command_block_id),
        max_depth: 1,
        ..Default::default()
    };
    let result = actor.query_blocks(context, filter).await.context("read the command's result")?
        .into_iter().find(|block| block.is_shell());
    let Some(result) = result else {
        // `kj wait` returned without a settled result: still running, or
        // waiting on something. Its own report says which.
        print!("{}", waited.stdout);
        eprint!("{}", waited.stderr);
        bail!("operation {} has not settled", submission.operation_id);
    };
    print!("{}", result.content);
    if !result.content.is_empty() && !result.content.ends_with('\n') { println!(); }
    Ok(match result.exit_code {
        Some(code) => exit_byte(code),
        None if result.status == Status::Error => 1,
        None => 0,
    })
}

/// A process exit code from a command's: 0–255 as is, anything else 1.
fn exit_byte(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}
