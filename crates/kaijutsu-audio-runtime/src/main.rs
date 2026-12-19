use anyhow::{Context, Result, bail};
use clap::Parser;
use kaijutsu_audio_runtime::{Engine, Options};
use kaijutsu_client::{ConnectionStatus, KeySource, PeerConfig, SshConfig, spawn_actor};
use kaijutsu_types::ContextId;
use std::time::Duration;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Debug, Parser)]
#[command(name = "kaijutsu-audiod", version, about = "Play kernel cues, report local MIDI, and retain PCM inputs over SSH",
    long_about = "Play kernel cues, report local MIDI, and retain PCM inputs over SSH.\n\n\
Devices may come and go while audiod runs. It reads the sound-card listing every 0.5 s, opens \
what the device policy selects, and reopens a device that fails, stalls, or returns under a new \
card number. The policy is audio.toml in the kernel's client config: /config/client/<host>/audio.toml, \
then /config/client/default/audio.toml, reread every 5 s. Without one, USB audio inputs are \
captured and cues play through the system output. Device patterns are case-insensitive \
substrings of a device's key (<card id>:<device>, e.g. bluebox:0), card id, driver, card name \
or device name; `*` matches all. --list-devices shows the keys.")]
struct Cli {
    /// Kernel SSH host.
    #[arg(long, default_value = "localhost")]
    host: String,
    /// Kernel SSH port.
    #[arg(long, default_value_t = 2222)]
    port: u16,
    /// SSH username; defaults to the local user.
    #[arg(long)]
    user: Option<String>,
    /// Private key file; defaults to the SSH agent.
    #[arg(long)]
    key: Option<std::path::PathBuf>,
    /// Skip known_hosts verification for testing.
    #[arg(long)]
    insecure: bool,
    /// Existing context id or label for MIDI capture and external clock
    /// reports. Omit to disable both. Attach it to a track before capturing.
    #[arg(long)]
    context: Option<String>,
    /// Disable PCM output; MIDI and inputs remain enabled on Linux.
    #[arg(long, conflicts_with = "output")]
    no_audio: bool,
    /// Disable MIDI input, output, discovery and exchanges.
    #[arg(long, conflicts_with = "context")]
    no_midi: bool,
    /// Play through the first present device matching PATTERN (or `system`),
    /// in place of audio.toml's `pcm.output.prefer`.
    #[arg(long, value_name = "PATTERN")]
    output: Option<String>,
    /// Capture the inputs matching PATTERN, in place of audio.toml's
    /// `pcm.inputs.include`. Repeatable. Each input retains at most 60 s /
    /// 16 MiB in daemon RAM; nothing leaves the node except a window an
    /// explicit `kj audio keep` asks for (no automatic uploads or disk
    /// recording).
    #[arg(long = "music-input", value_name = "PATTERN", conflicts_with = "no_music_input")]
    music_input: Vec<String>,
    /// Capture no PCM input, whatever audio.toml says.
    #[arg(long)]
    no_music_input: bool,
    /// Refuse `kj audio keep` of PCM sources on this node; MIDI keeps and
    /// in-RAM capture continue.
    #[arg(long)]
    hold_pcm_keep: bool,
    /// Never open devices matching PATTERN, for input or output, in addition
    /// to audio.toml's exclusions. Repeatable.
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,
    /// List the PCM devices present, with their keys, and exit without connecting.
    #[arg(long, visible_aliases = ["list-outputs", "list-music-inputs"])]
    list_devices: bool,
    /// Request Linux SCHED_RR priority for timing threads (1–99).
    /// Zero keeps the inherited policy. Permission failure warns and continues.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=99))]
    rt_priority: u8,
    /// Seconds allowed for initial connection and context resolution.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    connect_timeout: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer().with_writer(std::io::stderr).with_ansi(false))
        .init();
    if cli.list_devices {
        for endpoint in kaijutsu_audio_runtime::devices::scan().map_err(anyhow::Error::msg)? {
            let direction = match (endpoint.capture, endpoint.playback) {
                (true, true) => "in+out",
                (true, false) => "in",
                (false, true) => "out",
                (false, false) => "-",
            };
            println!("{}\t{direction}\t{}\t{}", endpoint.key(), endpoint.driver, endpoint.display());
        }
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    runtime.block_on(async move {
        let result = local.run_until(run(cli)).await;
        drop(local);
        result
    })
}

async fn run(cli: Cli) -> Result<()> {
    let node = format!("audio/{}", hostname::get()?.to_string_lossy());
    let options = Options {
        audio: !cli.no_audio,
        midi: !cli.no_midi && cfg!(target_os = "linux"),
        output: cli.output,
        rt_priority: cli.rt_priority,
        config_client: None,
        node: node.clone(),
        pcm_inputs: !cli.no_music_input,
        music_inputs: cli.music_input,
        exclude: cli.exclude,
    };
    if !options.audio && !options.midi && !options.pcm_inputs {
        bail!("enable audio, MIDI or music inputs");
    }
    if cli.context.is_some() && !options.midi { bail!("MIDI capture requires a Linux MIDI backend"); }
    let ssh = SshConfig {
        host: cli.host,
        port: cli.port,
        username: cli.user.unwrap_or_else(whoami::username),
        key_source: cli.key.map(KeySource::from_file).unwrap_or(KeySource::Agent),
        host_key_policy: kaijutsu_client::HostKeyPolicy::from_insecure(cli.insecure),
    };
    let instance = format!("kaijutsu-audiod-{}", uuid::Uuid::new_v4());
    let actor = spawn_actor(ssh.clone(), None, instance.clone(), false);
    let context = tokio::time::timeout(Duration::from_secs(cli.connect_timeout), async {
        let mut status = actor.watch_status();
        // The first command wakes an idle actor and may return NotReady.
        // Readiness comes from the status level, not that command's result.
        let _ = actor.whoami().await;
        status.wait_for(|s| matches!(s, ConnectionStatus::Connected { .. } | ConnectionStatus::Terminal { .. }))
            .await.context("wait for kernel")?;
        if let ConnectionStatus::Terminal { reason } = actor.current_status() { bail!(reason); }
        let target = match cli.context.as_deref() {
            None => None,
            Some(reference) => {
                let context = if let Ok(id) = ContextId::parse(reference) {
                    actor.list_contexts().await?.into_iter().find(|c| c.id == id)
                } else { actor.resolve_context_label(reference).await? };
                let context = context.with_context(|| format!("capture context '{reference}' does not exist"))?;
                if context.archived || context.concluded_at.is_some() { bail!("capture context '{reference}' is not live"); }
                actor.join_context(context.id).await?;
                Some(context.id)
            }
        };
        Ok::<_, anyhow::Error>(target)
    }).await.context("kernel connection timed out")??;

    // The kernel admits this node only when the key we authenticated with is
    // bound to the character named exactly `node`; an older kernel lacks the
    // method and the attach says so. Neither falls back.
    let (peer_tx, peer_rx) = std::sync::mpsc::channel();
    actor.attach_audio_node(PeerConfig { nick: node.clone(), instance: instance.clone() }, peer_tx)
        .await.with_context(|| format!("register audio node '{node}' (the SSH key must be bound to the character '{node}')"))?;
    // Taken before `actor` moves into the engine; `status` reports what the
    // pinger has learned about the kernel's clock.
    let clock = actor.clock_handle();
    let mut engine = Engine::start(actor, ssh.clone(), context, options.clone()).map_err(anyhow::Error::msg)?;
    let mut capture = kaijutsu_audio_runtime::CaptureControl::new(&engine, ssh.clone(), node, instance);
    if cli.hold_pcm_keep { capture = capture.hold_pcm_keep(); }
    tracing::info!(host = ssh.host, port = ssh.port, ?context, ?options, "audio node running; kernel drives playback");
    let mut health = tokio::time::interval(Duration::from_millis(100));
    let stopped = shutdown_signal();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            result = &mut stopped => { result?; break; }
            _ = health.tick() => {
                if engine.is_finished() {
                    engine.shutdown().map_err(anyhow::Error::msg)?;
                    bail!("audio runtime stopped unexpectedly");
                }
                while let Ok(request) = peer_rx.try_recv() {
                    let result = if request.action == "status" {
                        serde_json::to_vec(&serde_json::json!({
                            "audio": options.audio, "midi": options.midi,
                            "output": options.output, "context": context.map(|id| id.to_string()),
                            "music_inputs": options.music_inputs,
                            "music_input_enabled": options.pcm_inputs,
                            "exclude": options.exclude,
                            "pcm_keep": !cli.hold_pcm_keep,
                            "rt_priority_requested": options.rt_priority,
                            "clock": clock.snapshot(),
                        })).map_err(|e| e.to_string())
                    } else {
                        let capture = capture.clone();
                        tokio::task::spawn_local(async move {
                            let result = capture.handle(&request.action, &request.params).await;
                            let _ = request.reply.send(result);
                        });
                        continue;
                    };
                    let _ = request.reply.send(result);
                }
                while engine.pulses.try_recv().is_ok() {}
            }
        }
    }
    capture.shutdown();
    engine.shutdown().map_err(anyhow::Error::msg)?;
    tracing::info!("audio node stopped");
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_devices_cannot_have_dependent_options() {
        assert!(Cli::try_parse_from(["kaijutsu-audiod", "--no-audio", "--output", "speakers"]).is_err());
        assert!(Cli::try_parse_from(["kaijutsu-audiod", "--no-midi", "--context", "ear"]).is_err());
        assert!(Cli::try_parse_from(["kaijutsu-audiod", "--rt-priority", "100"]).is_err());
    }

    #[test]
    fn device_pins_are_repeatable_and_inputs_can_be_turned_off() {
        let defaults = Cli::try_parse_from(["kaijutsu-audiod"]).unwrap();
        assert!(defaults.music_input.is_empty() && defaults.exclude.is_empty());
        assert!(!defaults.no_music_input && !defaults.list_devices);
        let cli = Cli::try_parse_from([
            "kaijutsu-audiod", "--no-audio", "--no-midi",
            "--music-input", "bluebox", "--music-input", "usb-audio",
            "--exclude", "keystep", "--exclude", "hdmi",
            "--list-music-inputs",
        ]).unwrap();
        assert_eq!(cli.music_input, ["bluebox", "usb-audio"]);
        assert_eq!(cli.exclude, ["keystep", "hdmi"]);
        assert!(cli.list_devices, "the old listing flags still list");
        assert!(Cli::try_parse_from(["kaijutsu-audiod", "--music-input", "x", "--no-music-input"]).is_err());
        assert!(!defaults.hold_pcm_keep, "PCM keep is published unless a node holds it");
        assert!(Cli::try_parse_from(["kaijutsu-audiod", "--hold-pcm-keep"]).unwrap().hold_pcm_keep);
    }
}
