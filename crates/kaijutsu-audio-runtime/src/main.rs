use anyhow::{Context, Result, bail};
use clap::Parser;
use kaijutsu_audio_runtime::{Engine, Options};
use kaijutsu_client::{AudioNodeInvocation, ConnectionStatus, KeySource, PeerConfig, SshConfig, spawn_audio_actor};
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
    /// Capture inputs matching PATTERN instead of audio.toml's
    /// `pcm.inputs.include`. Repeatable. In-RAM history follows the
    /// `[retention]` policy. `kj audio keep` selects up to 60 s; each keep or
    /// snapshot part is capped at 16 MiB. This option does not automatically
    /// transfer captured audio to the kernel or record it to disk.
    #[arg(long = "music-input", value_name = "PATTERN", conflicts_with = "no_music_input")]
    music_input: Vec<String>,
    /// Capture no PCM input, whatever audio.toml says.
    #[arg(long)]
    no_music_input: bool,
    /// Refuse PCM keeps on this node, including PCM parts of `kj audio snapshot`.
    /// MIDI keeps and in-RAM PCM capture continue.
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
    let actor = spawn_audio_actor(ssh.clone(), instance.clone());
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
                let id = ContextId::parse(reference).with_context(|| {
                    format!(
                        "capture context '{reference}' must be a ContextId UUID \
                         (audio rig connections run on kaijutsu-audio without kaijutsu-ui)"
                    )
                })?;
                Some(id)
            }
        };
        Ok::<_, anyhow::Error>(target)
    }).await.context("kernel connection timed out")??;

    // The kernel admits this node only when the key we authenticated with is
    // bound to the character named exactly `node`. A refusal ends the daemon.
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    actor.attach_audio_node(PeerConfig { nick: node.clone(), instance: instance.clone() }, peer_tx)
        .await.with_context(|| format!("register audio node '{node}' (the SSH key must be bound to the character '{node}')"))?;
    // Taken before `actor` moves into the engine; `status` reports what the
    // pinger has learned about the kernel's clock.
    let clock = actor.clock_handle();
    let mut engine = Engine::start(actor, ssh.clone(), context, options.clone()).map_err(anyhow::Error::msg)?;
    let mut capture = kaijutsu_audio_runtime::CaptureControl::new(&engine, node, instance);
    if cli.hold_pcm_keep { capture = capture.hold_pcm_keep(); }
    tracing::info!(host = ssh.host, port = ssh.port, ?context, ?options, "audio node running; kernel drives playback");
    let health = tokio::time::interval(Duration::from_millis(100));
    let capture_control = &capture;
    let options = &options;
    let clock = &clock;
    let hold_pcm_keep = cli.hold_pcm_keep;
    run_control_loop(
        &mut engine,
        &mut peer_rx,
        health,
        shutdown_signal(),
        |engine| {
            if engine.is_finished() {
                engine.shutdown().map_err(anyhow::Error::msg)?;
                bail!("audio runtime stopped unexpectedly");
            }
            Ok(())
        },
        |request| async move {
            let result = if request.action == "status" {
                serde_json::to_vec(&serde_json::json!({
                    "audio": options.audio, "midi": options.midi,
                    "output": options.output, "context": context.map(|id| id.to_string()),
                    "music_inputs": options.music_inputs,
                    "music_input_enabled": options.pcm_inputs,
                    "exclude": options.exclude,
                    "pcm_keep": !hold_pcm_keep,
                    "rt_priority_requested": options.rt_priority,
                    "clock": clock.snapshot(),
                })).map_err(|e| e.to_string())
            } else {
                capture_control.handle(&request.action, &request.params).await
            };
            let _ = request.reply.send(result);
        },
        |engine| while engine.pulses.try_recv().is_ok() {},
    ).await?;
    capture.shutdown();
    engine.shutdown().map_err(anyhow::Error::msg)?;
    tracing::info!("audio node stopped");
    Ok(())
}

async fn run_control_loop<S, F: std::future::Future<Output = ()>>(
    state: &mut S,
    peer_rx: &mut tokio::sync::mpsc::Receiver<AudioNodeInvocation>,
    mut health: tokio::time::Interval,
    stopped: impl std::future::Future<Output = std::io::Result<()>>,
    mut check_health: impl FnMut(&mut S) -> Result<()>,
    mut dispatch: impl FnMut(AudioNodeInvocation) -> F,
    mut drain_pulses: impl FnMut(&mut S),
) -> Result<()> {
    // Keep one ordered handler alive across health ticks without spawning it.
    let in_flight: Option<F> = None;
    tokio::pin!(stopped, in_flight);
    let mut mailbox_open = true;
    loop {
        let dispatching = in_flight.is_some();
        tokio::select! {
            result = &mut stopped => return result.map_err(Into::into),
            _ = health.tick() => {
                check_health(state)?;
                drain_pulses(state);
            }
            request = peer_rx.recv(), if mailbox_open && !dispatching => {
                match request {
                    Some(request) => in_flight.set(Some(dispatch(request))),
                    None => mailbox_open = false,
                }
            }
            () = async { in_flight.as_mut().as_pin_mut().expect("in-flight handler").await }, if dispatching => {
                in_flight.set(None);
            }
        }
    }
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

    async fn control_dispatch_delays<const N: usize>() -> [Duration; N] {
        use tokio::{sync::oneshot, time::Instant};

        let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(1);
        let (stop_tx, stop_rx) = oneshot::channel();
        let health = tokio::time::interval(Duration::from_millis(100));
        let mut state = ();
        let exercise = async move {
            let mut delays = [Duration::ZERO; N];
            for (index, delay) in delays.iter_mut().enumerate() {
                let (reply, response) = oneshot::channel();
                let sent = Instant::now();
                peer_tx.try_send(AudioNodeInvocation {
                    action: "inventory".into(),
                    params: index.to_le_bytes().to_vec(),
                    reply,
                }).ok().expect("control mailbox accepts request");
                let bytes = tokio::time::timeout(Duration::from_secs(1), response)
                    .await.expect("daemon control loop answers request")
                    .expect("daemon sends its reply").expect("fixture succeeds");
                *delay = sent.elapsed();
                assert_eq!(bytes.as_slice(), &index.to_le_bytes());
            }
            stop_tx.send(()).expect("control loop waits for shutdown");
            delays
        };
        let control = run_control_loop(
            &mut state,
            &mut peer_rx,
            health,
            async { stop_rx.await.expect("fixture signals shutdown"); Ok(()) },
            |_| Ok(()),
            |request| async move {
                assert_eq!(request.action, "inventory");
                request.reply.send(Ok(request.params)).expect("fixture waits for reply");
            },
            |_| {},
        );
        // Queue the first request before the control loop polls the initial health tick.
        let (delays, result) = tokio::join!(biased; exercise, control);
        result.expect("control loop shuts down");
        delays
    }

    #[tokio::test(start_paused = true)]
    async fn control_dispatches_on_initial_health_tick() {
        let [first] = control_dispatch_delays().await;
        assert!(first < Duration::from_millis(100), "initial request waited {first:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn second_request_dispatches_without_next_health_tick() {
        let [_, second] = control_dispatch_delays().await;
        assert_eq!(second, Duration::ZERO, "second request should not wait for a health tick");
    }

    #[tokio::test(start_paused = true)]
    async fn pending_request_keeps_health_and_shutdown_live_without_draining_mailbox() {
        use tokio::sync::{Notify, mpsc, oneshot};

        let (peer_tx, mut peer_rx) = mpsc::channel(1);
        let (start_tx, mut start_rx) = mpsc::channel(2);
        let (stop_tx, stop_rx) = oneshot::channel();
        let release = &Notify::new();
        let health_ran = &Notify::new();
        let start_tx = &start_tx;
        let mut checks = 0;
        let control = run_control_loop(
            &mut checks,
            &mut peer_rx,
            tokio::time::interval(Duration::from_millis(100)),
            async { stop_rx.await.expect("fixture signals shutdown"); Ok(()) },
            |checks| {
                *checks += 1;
                if *checks == 2 { health_ran.notify_one(); }
                Ok(())
            },
            |request| async move {
                start_tx.try_send(request.params[0]).expect("record handler start");
                release.notified().await;
                let _ = request.reply.send(Ok(request.params));
            },
            |_| {},
        );
        let exercise = async {
            let enqueue = |id| {
                let (reply, response) = oneshot::channel();
                let queued = peer_tx.try_send(AudioNodeInvocation {
                    action: "inventory".into(), params: vec![id], reply,
                });
                (queued, response)
            };
            let (queued, first) = enqueue(1);
            assert!(queued.is_ok());
            assert_eq!(start_rx.recv().await, Some(1));
            let (queued, second) = enqueue(2);
            assert!(queued.is_ok());
            health_ran.notified().await;
            assert!(matches!(enqueue(3).0, Err(mpsc::error::TrySendError::Full(_))));
            assert!(matches!(start_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

            release.notify_one();
            assert_eq!(first.await.unwrap().unwrap(), vec![1]);
            assert_eq!(start_rx.recv().await, Some(2));
            stop_tx.send(()).expect("control loop waits for shutdown");
            assert!(second.await.is_err(), "shutdown drops the pending handler");
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(exercise, control)
        }).await.expect("control loop progresses while a handler waits");
        result.expect("control loop shuts down");
    }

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
