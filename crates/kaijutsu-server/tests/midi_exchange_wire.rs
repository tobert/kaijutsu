//! e2e: the MIDI **exchange** wire surface — `kj midi identify` travelling
//! kernel → registry → server bridge → `AudioEvents.exchange` (over
//! `kaijutsu-audio`) → a sink and back, over a real SSH + Cap'n Proto
//! round-trip (`docs/audio-io.md` "SysEx: the exchange pattern", slice 1 step 5).

use crate::common;
use common::{create_context, run_local};
use crate::peer_authority_wire::{Extra, world};

use std::sync::Arc;
use std::time::Duration;

use kaijutsu_client::{AudioHandle, KernelHandle, MidiExchangeSlot, audio_events_client};
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, Status};

const AUDIO_SINK: Extra = Extra {
    name: "sink",
    character: Some("audio/wire"),
    retired: false,
};

/// An Arturia-shaped Identity Reply — what a KeyStep Pro answers.
const IDENTITY_REPLY: [u8; 17] = [
    0xF0, 0x7E, 0x00, 0x06, 0x02, 0x00, 0x20, 0x6B, 0x01, 0x00, 0x02, 0x00, 0x01, 0x00, 0x03,
    0x04, 0xF7,
];

async fn shell_exec_wait(
    kernel: &KernelHandle,
    code: &str,
    context_id: ContextId,
) -> (String, Status) {
    let cmd = kernel
        .shell_execute(code, context_id, false)
        .await
        .unwrap_or_else(|e| panic!("shell_execute({code:?}) failed: {e}"));
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if std::time::Instant::now() > deadline {
            panic!("shell_exec_wait({code:?}) timed out");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let blocks = kernel
            .get_blocks(context_id, &BlockQuery::All)
            .await
            .unwrap_or_default();
        if let Some(out) = blocks
            .iter()
            .find(|b| b.kind == BlockKind::ToolResult && b.tool_call_id == Some(cmd))
            && matches!(out.status, Status::Done | Status::Error)
        {
            let mut text = out.content.clone();
            if let Some(err) = out.stderr.as_ref() {
                text.push_str(err);
            }
            return (text, out.status);
        }
    }
}

/// Seat a stand-in audio rig sink on `kaijutsu-audio` (`subscribeAudioEvents`
/// + `reportMidiPresence`) answering `answer` to every exchange.
async fn seat_a_sink(
    audio_handle: &AudioHandle,
    answer: Result<Vec<u8>, String>,
) -> Arc<MidiExchangeSlot> {
    let slot = MidiExchangeSlot::new();
    let (event_tx, _events) = tokio::sync::broadcast::channel(64);
    let callback = audio_events_client(event_tx, slot.clone());
    audio_handle
        .subscribe_audio_events(callback, "exchange")
        .await
        .expect("subscribeAudioEvents registers the exchange bridge");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    slot.install(tx);
    tokio::task::spawn_local(async move {
        while let Some(req) = rx.recv().await {
            let _ = req.reply.send(answer.clone());
        }
    });

    audio_handle
        .report_midi_presence(
            "keystep-pro",
            true,
            "alsa",
            &[("KeyStep Pro MIDI 1".to_string(), "24:0".to_string())],
            1,
            "wire-test-host",
        )
        .await
        .expect("reportMidiPresence");
    slot
}

#[test]
fn identify_round_trips_over_the_wire_and_files_a_pulled_fact() {
    run_local(|| async {
        let w = world(&[AUDIO_SINK]).await;
        let (_root_client, kernel) = w.handle("root").await;
        let (_audio_client, audio_rig) = w.audio_rig_handle("sink").await;
        let ctx = create_context(&kernel, "main").await.unwrap();
        let _ = kernel.join_context(ctx, "midi-exchange-wire").await.unwrap();

        let _slot = seat_a_sink(&audio_rig, Ok(IDENTITY_REPLY.to_vec())).await;

        let (out, status) = shell_exec_wait(&kernel, "kj midi identify keystep-pro", ctx).await;
        assert_eq!(status, Status::Done, "identify failed: {out}");
        assert!(out.contains("Arturia (00206b)"), "output: {out}");
        assert!(out.contains("/run/midi/keystep-pro"), "output: {out}");

        let (view, status) = shell_exec_wait(&kernel, "cat /run/midi/keystep-pro", ctx).await;
        assert_eq!(status, Status::Done, "cat failed: {view}");
        assert!(view.contains("\"pulled\""), "the /run view must tag it pulled: {view}");
        assert!(view.contains("00206b"), "view: {view}");
        assert!(
            view.contains("wire-test-host"),
            "the sink-reported facts keep their own provenance: {view}"
        );
    });
}

#[test]
fn a_sinks_refusal_reaches_the_player_over_the_wire() {
    run_local(|| async {
        let w = world(&[AUDIO_SINK]).await;
        let (_root_client, kernel) = w.handle("root").await;
        let (_audio_client, audio_rig) = w.audio_rig_handle("sink").await;
        let ctx = create_context(&kernel, "main").await.unwrap();
        let _ = kernel.join_context(ctx, "midi-exchange-wire").await.unwrap();

        let _slot = seat_a_sink(
            &audio_rig,
            Err("no matching reply from 24:0 within 2s".to_string()),
        )
        .await;

        let (out, status) = shell_exec_wait(&kernel, "kj midi identify keystep-pro", ctx).await;
        assert_eq!(status, Status::Error, "a refusal must be an error: {out}");
        assert!(out.contains("no matching reply from 24:0"), "output: {out}");
    });
}

#[test]
fn a_client_with_no_sink_installed_refuses_immediately() {
    run_local(|| async {
        let w = world(&[AUDIO_SINK]).await;
        let (_root_client, kernel) = w.handle("root").await;
        let (_audio_client, audio_rig) = w.audio_rig_handle("sink").await;
        let ctx = create_context(&kernel, "main").await.unwrap();
        let _ = kernel.join_context(ctx, "midi-exchange-wire").await.unwrap();

        let slot = seat_a_sink(&audio_rig, Ok(IDENTITY_REPLY.to_vec())).await;
        slot.clear();

        let started = std::time::Instant::now();
        let (out, status) = shell_exec_wait(&kernel, "kj midi identify keystep-pro", ctx).await;
        assert_eq!(status, Status::Error, "output: {out}");
        assert!(out.contains("no MIDI exchange sink"), "output: {out}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "an empty seat must refuse at once, not wait out the ladder"
        );
    });
}

#[test]
fn identify_without_any_presence_report_is_an_unknown_state_error() {
    run_local(|| async {
        let w = world(&[AUDIO_SINK]).await;
        let (_root_client, kernel) = w.handle("root").await;
        let ctx = create_context(&kernel, "main").await.unwrap();
        let _ = kernel.join_context(ctx, "midi-exchange-wire").await.unwrap();

        let (out, status) = shell_exec_wait(&kernel, "kj midi identify keystep-pro", ctx).await;
        assert_eq!(status, Status::Error, "output: {out}");
        assert!(out.contains("UNKNOWN"), "output: {out}");
        assert!(out.contains("not the same as absent"), "output: {out}");
    });
}
