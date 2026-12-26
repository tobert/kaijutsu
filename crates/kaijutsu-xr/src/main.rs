//! CLI entry point for `kaijutsu-xr` (BSB2 OpenXR runtime + environment probe).

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kaijutsu_xr::distance;
#[cfg(feature = "openxr")]
use kaijutsu_xr::voice::VoiceBackend;

const DEFAULT_SAMPLE_ABC: &str = "\
X:1
T:Bb Trombone Flat-Key Check
C:Kaijutsu XR
M:4/4
L:1/8
Q:1/4=112
V:1 name=\"Trombone 1\"
V:2 name=\"Trombone 2\"
K:Bb clef=bass
V:1
\"Bbmaj7\" B,2 D2 F2 A2 | \"Gm7\" G4 !mf! !<(! F2 E2 | \"Cm7\" D2 C2 B,2 !<)! !f! A,2 | \"F7\" B,6 z2 |]
V:2
F,,4 D,,4 | E,,4 C,,4 | F,,4 D,,4 | B,,,6 z2 |]
";

#[derive(Parser)]
#[command(name = "kaijutsu-xr", about = "VR-first spatial client for Kaijutsu (BSB2 / OpenXR)")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Launch the live OpenXR headset session (requires `--features openxr`).
    Run {
        /// Optional path to an ABC score file.
        #[arg(long)]
        abc: Option<PathBuf>,
        /// Optional voice id or name to isolate (refuses loudly if missing).
        #[arg(long)]
        voice: Option<String>,
        /// Initial tempo in BPM for the room beat ring and cursor.
        #[arg(long, default_value_t = 112.0)]
        bpm: f64,
        /// Initial distance step on the shared 1..9 scale (6 = 6.8 m).
        #[arg(long, default_value_t = 6)]
        dist: u8,
        /// Optional SSH server host[:port] for read-only live attach (e.g. zorak or zorak:2222).
        #[arg(long)]
        connect: Option<String>,
        /// SSH username when using `--connect` (defaults to current user).
        #[arg(long)]
        user: Option<String>,
        /// Optional track name to watch when using `--connect` (defaults to first playing track).
        #[arg(long)]
        track: Option<String>,
        /// Optional live context label or ID prefix to watch (e.g. astra or banto).
        #[arg(long)]
        context: Option<String>,
        /// Directory where on-demand timestamped `.y4m` clips are saved (toggle with `rec` / gamepad Select).
        #[arg(long, default_value = "kaijutsu-xr-captures")]
        record_dir: PathBuf,
        #[cfg(feature = "openxr")]
        #[command(flatten)]
        key: kaijutsu_client::KeyArgs,
    },
    /// Report local OpenXR runtime environment details.
    Probe,
}

#[cfg(feature = "openxr")]
fn parse_host_port(raw: &str) -> (String, u16) {
    if let Some((host, port)) = raw.rsplit_once(':')
        && let Ok(p) = port.parse::<u16>()
    {
        return (host.to_string(), p);
    }
    (raw.to_string(), kaijutsu_client::constants::DEFAULT_SSH_PORT)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Run {
            abc,
            voice,
            bpm,
            dist,
            connect,
            user,
            track,
            context,
            record_dir,
            #[cfg(feature = "openxr")]
            key,
        } => {
            let source = match abc {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => DEFAULT_SAMPLE_ABC.to_string(),
            };
            #[cfg(feature = "openxr")]
            {
                let live = match connect {
                    Some(target) => {
                        let (host, port) = parse_host_port(&target);
                        let key_source = kaijutsu_client::resolve_key_source(
                            key.key_fingerprint,
                            key.key_file,
                            std::env::var("KAIJUTSU_KEY_FINGERPRINT").ok(),
                            std::env::var("KAIJUTSU_KEY_FILE").ok(),
                        )
                        .map_err(|e| anyhow::anyhow!("resolving SSH key: {e}"))?;
                        Some(kaijutsu_xr::live::LiveConfig {
                            host,
                            port,
                            username: user.unwrap_or_else(whoami::username),
                            key_source,
                            track,
                            context,
                        })
                    }
                    None => None,
                };
                kaijutsu_xr::xr_session::run(kaijutsu_xr::xr_session::RunOptions {
                    abc_source: source,
                    initial_voice: voice,
                    bpm,
                    initial_dist: dist,
                    voice_backend: VoiceBackend::Lfm3Omni,
                    record_dir,
                    live,
                })?;
            }
            #[cfg(not(feature = "openxr"))]
            {
                let _ = (source, voice, bpm, dist, connect, user, track, context, record_dir);
                anyhow::bail!(
                    "kaijutsu-xr was built without the `openxr` feature; rebuild with `cargo build -p kaijutsu-xr --features openxr`"
                );
            }
        }
        Command::Probe => {
            let xr_json = std::env::var("XR_RUNTIME_JSON").ok();
            println!(
                "kaijutsu-xr probe: comfortable_dist={:.1}m, openxr_feature={}, XR_RUNTIME_JSON={}",
                distance::metres(distance::COMFORTABLE),
                cfg!(feature = "openxr"),
                xr_json.as_deref().unwrap_or("(unset)"),
            );
        }
    }
    Ok(())
}
