use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod audit;
use audit::Audit;

use anyhow::{Result, ensure};
use clap::Parser;
use kaijutsu_client::ssh::{HostKeyPolicy, KeySource, SshClient, SshConfig};
use kaijutsu_types::SSH_KAISHD_SUBSYSTEM;
use kaijutsu_types::kaishd::{Hello, MAX_FRAME, Reply, Request};
use russh::keys::{HashAlg, load_secret_key};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::timeout;

mod workspace;
use workspace::Workspace;

#[cfg(all(test, target_os = "linux"))]
mod tests;

const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(about)]
struct Args {
    #[arg(long)]
    host: String,
    #[arg(long)]
    port: u16,
    #[arg(long, default_value = "kaishd")]
    username: String,
    /// Enrolled provider's unencrypted OpenSSH private key.
    #[arg(long)]
    key_file: PathBuf,
    /// Required OpenSSH SHA256:... host key fingerprint.
    #[arg(long)]
    server_fingerprint: String,
    #[arg(long)]
    workspace: String,
    #[arg(long)]
    generation: String,
    /// Local checkout exposed to the kernel.
    #[arg(long)]
    root: PathBuf,
    /// Refuse Git reads even when the kernel admits them.
    #[arg(long)]
    deny_git: bool,
}

fn valid_label(label: &str) -> bool {
    (1..=128).contains(&label.len())
        && label.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(valid_label(&args.workspace) && valid_label(&args.generation),
        "workspace and generation must each match [A-Za-z0-9_-]{{1,128}}");
    let workspace = Workspace::open(&args.root, args.deny_git)?;
    let key = load_secret_key(&args.key_file, None)?;
    let hello = Hello {
        version: 1,
        provider: key.public_key().fingerprint(HashAlg::Sha256).to_string(),
        workspace: args.workspace,
        generation: args.generation,
    };
    let mut ssh = SshClient::new(SshConfig {
        host: args.host,
        port: args.port,
        username: args.username,
        key_source: KeySource::InMemory(Arc::new(key)),
        host_key_policy: HostKeyPolicy::PinnedFingerprint(args.server_fingerprint),
    });
    let channel = timeout(IO_TIMEOUT, ssh.connect_subsystem(SSH_KAISHD_SUBSYSTEM)).await??;
    serve(channel.into_stream(), hello, workspace, Audit::from_env()).await
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), mut bytes: Vec<u8>) -> Result<()> {
    ensure!(bytes.len() < MAX_FRAME, "outgoing frame too large");
    bytes.push(b'\n');
    timeout(IO_TIMEOUT, async {
        writer.write_all(&bytes).await?;
        writer.flush().await
    }).await??;
    Ok(())
}

async fn frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Vec<u8>>> {
    // Idle providers stay connected. Start the deadline with the first byte.
    if reader.fill_buf().await?.is_empty() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    let mut bounded = reader.take(MAX_FRAME as u64);
    timeout(IO_TIMEOUT, bounded.read_until(b'\n', &mut bytes)).await??;
    ensure!(bytes.last() == Some(&b'\n'), "oversized or truncated frame");
    Ok(Some(bytes))
}

async fn register(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), hello: &Hello) -> Result<()> {
    send(stream, serde_json::to_vec(hello)?).await?;
    const READY: &[u8] = b"ready-v1\n";
    let mut ack = [0; READY.len()];
    timeout(IO_TIMEOUT, stream.read_exact(&mut ack)).await??;
    ensure!(ack.as_slice() == READY, "provider registration not acknowledged");
    Ok(())
}

async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    hello: Hello,
    workspace: Workspace,
    audit: Option<Audit>,
) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let start = Instant::now();
    let ready = register(&mut stream, &hello).await;
    if let Some(log) = &audit {
        log.registration(start, ready.is_ok());
    }
    ready?;
    let workspace = Arc::new(workspace);
    while let Some(bytes) = frame(&mut stream).await? {
        let req: Request = serde_json::from_slice(&bytes)?;
        let start = Instant::now();
        let admission = if req.workspace != hello.workspace || req.generation != hello.generation {
            Err(anyhow::anyhow!("workspace or generation mismatch"))
        } else {
            workspace.admit(&req.command)
        };
        let admitted = admission.is_ok();
        let outcome: Result<bool> = async {
            let result = match admission {
                Err(e) => Err(e.to_string()),
                Ok(run) => {
                    // A stuck filesystem must not block runtime shutdown or accumulate workers.
                    // On timeout drop the connection and exit the process.
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let root = Arc::clone(&workspace);
                    std::thread::Builder::new().spawn(move || {
                        let _ = tx.send(run(&root).map_err(|e| e.to_string()));
                    })?;
                    timeout(Duration::from_secs(3), rx).await??
                }
            };
            let mut reply = Reply { id: req.id.clone(), result };
            let mut encoded = serde_json::to_vec(&reply)?;
            if encoded.len() >= MAX_FRAME {
                reply.result = Err("output exceeds frame limit".into());
                encoded = serde_json::to_vec(&reply)?;
            }
            send(&mut stream, encoded).await?;
            Ok(reply.result.is_ok())
        }.await;
        if let Some(log) = &audit {
            log.request(start, &req.id, admitted, matches!(outcome, Ok(true)));
        }
        outcome?;
    }
    Ok(())
}
