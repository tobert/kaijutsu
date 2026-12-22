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
        /// Initial distance step on the shared 1..9 scale (5 = 4.0 m).
        #[arg(long, default_value_t = 5)]
        dist: u8,
    },
    /// Report local OpenXR runtime environment details.
    Probe,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Run {
            abc,
            voice,
            bpm,
            dist,
        } => {
            let source = match abc {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => DEFAULT_SAMPLE_ABC.to_string(),
            };
            #[cfg(feature = "openxr")]
            {
                kaijutsu_xr::xr_session::run(kaijutsu_xr::xr_session::RunOptions {
                    abc_source: source,
                    initial_voice: voice,
                    bpm,
                    initial_dist: dist,
                    voice_backend: VoiceBackend::Lfm3Omni,
                })?;
            }
            #[cfg(not(feature = "openxr"))]
            {
                let _ = (source, voice, bpm, dist);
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
