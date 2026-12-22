//! CLI harness for `kaijutsu-xr` (score layout preview + runtime probe).

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kaijutsu_abc::engrave::EngravingOptions;
use kaijutsu_xr::distance;
use kaijutsu_xr::score_panel::ScorePanel;

const DEFAULT_SAMPLE_ABC: &str = "\
X:1
T:Bb Trombone Flat-Key Check
C:Kaijutsu XR preview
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
#[command(name = "kaijutsu-xr", about = "Lean spatial/XR client scaffold for Kaijutsu")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lay out an ABC score with `lay_out` and write an SVG preview with an optional beat cursor.
    Preview {
        /// Optional path to an ABC file (uses a Bb bass-clef sample when omitted).
        #[arg(long)]
        abc: Option<PathBuf>,
        /// Optional voice id or name to isolate (refuses loudly if missing).
        #[arg(long)]
        voice: Option<String>,
        /// Page engraving width in SVG units.
        #[arg(long, default_value_t = 680.0)]
        width: f64,
        /// Optional beat coordinate (quarter notes from start) to mark with a cursor.
        #[arg(long)]
        beat: Option<f64>,
        /// Output SVG path.
        #[arg(long, default_value = "/tmp/kaijutsu-xr-preview.svg")]
        out: PathBuf,
    },
    /// Report local environment readiness for the future OpenXR + Vulkan backend.
    Probe,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Preview {
            abc,
            voice,
            width,
            beat,
            out,
        } => {
            let source = match abc {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => DEFAULT_SAMPLE_ABC.to_string(),
            };
            let opts = EngravingOptions::default();
            let panel = ScorePanel::from_abc(&source, width, &opts, voice.as_deref())
                .map_err(|e| anyhow::anyhow!(e))?;
            let svg = panel.to_preview_svg(beat, "#d9480f");
            std::fs::write(&out, svg)
                .with_context(|| format!("writing {}", out.display()))?;
            println!(
                "wrote {} ({} systems, {} bars{})",
                out.display(),
                panel.layout.systems.len(),
                panel.bars().len(),
                match beat.and_then(|b| panel.cursor_at(b)) {
                    Some(c) => format!(", cursor bar {} beat {:.2}", c.bar_number, c.beat_in_bar),
                    None => String::new(),
                }
            );
        }
        Command::Probe => {
            let xr_json = std::env::var("XR_RUNTIME_JSON").ok();
            let wayland = std::env::var("WAYLAND_DISPLAY").ok();
            println!(
                "kaijutsu-xr probe: comfortable_dist={:.1}m, XR_RUNTIME_JSON={}, WAYLAND_DISPLAY={}",
                distance::metres(distance::COMFORTABLE),
                xr_json.as_deref().unwrap_or("(unset)"),
                wayland.as_deref().unwrap_or("(unset)"),
            );
        }
    }
    Ok(())
}
