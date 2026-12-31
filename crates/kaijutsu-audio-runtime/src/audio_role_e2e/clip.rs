use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kaijutsu_audio::{CLIP_MIME, CuePayload, RenderCue};
use kaijutsu_cas::ContentStore;
use kaijutsu_client::{ConnectionStatus, ServerEvent};
use kaijutsu_kernel::flows::BlockFlow;
use kaijutsu_types::ContextId;
use tokio::sync::broadcast;

use super::{World, run_local};
use crate::audio_sched::{SchedulerCmd, test_handle, test_wav_bytes};
use crate::dj::{CasPrefetch, PrefetchKind, dispatch_render_cue, handle_prefetch_outcome};

fn epoch_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
}

async fn recv_cue(events: &mut broadcast::Receiver<ServerEvent>, context: ContextId) -> RenderCue {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerEvent::RenderCue { context_id, cue } = events.recv().await.unwrap()
                && context_id == context
            {
                return cue;
            }
        }
    }).await.expect("render cue must reach the audio role over SSH")
}

#[test]
#[ignore = "requires the ephemeral SSH audio-role fixture"]
fn cold_cas_clip_schedules_over_audio_role() {
    let cache = tempfile::tempdir().unwrap();
    let (prefetch, mut outcomes) = CasPrefetch::with_test_cache(cache.path().to_owned());
    // Keep the last owner outside the async harness, where the runtime can drop.
    let prefetch_owner = std::sync::Arc::new(prefetch);
    let prefetch = prefetch_owner.clone();
    run_local(move || async move {
        let prefetch = prefetch.as_ref();
        let world = World::start().await;
        let root = world.root().await;
        let (context_id, _) = root.get_context_id().await.unwrap();
        let attached = world.attach().await;
        let mut events = attached.actor.subscribe_events();
        let connected = matches!(attached.actor.current_status(), ConnectionStatus::Connected { .. });
        assert!(connected, "audio subscription must be live before publishing");
        let (scheduler, commands) = test_handle();
        let kernel = &world.kernel.kernel;
        let config = Some(&world.audio_ssh);

        let inline_wav = test_wav_bytes();
        kernel.block_flows().publish(BlockFlow::RenderCue {
            context_id,
            cue: RenderCue::now_inline("audio/wav", inline_wav.clone()),
        });
        let inline = recv_cue(&mut events, context_id).await;
        dispatch_render_cue(&inline, Instant::now(), epoch_ns(), connected, config, Some(&scheduler), prefetch);
        match commands.try_recv().expect("inline WAV control schedules without CAS") {
            SchedulerCmd::PlayNow { bytes } => assert_eq!(bytes, inline_wav),
            cmd => panic!("inline WAV control must play now, got {cmd:?}"),
        }
        assert!(commands.is_empty(), "inline WAV schedules exactly once");
        assert!(outcomes.is_empty(), "inline WAV does not prefetch");

        // Extend the synthetic PCM data by silence so the media spans multiple chunks.
        let mut wav = inline_wav;
        let pcm_len = 256 * 1024u32;
        wav.resize(44 + pcm_len as usize, 0);
        wav[4..8].copy_from_slice(&(36 + pcm_len).to_le_bytes());
        wav[40..44].copy_from_slice(&pcm_len.to_le_bytes());
        let media = kernel.cas().store(&wav, "audio/wav").unwrap();
        let json = format!(r#"{{"v":1,"media":"{media}","mime":"audio/wav","label":"fixture","src_offset_ms":10,"src_len_ms":20,"gain_db":-6.0}}"#);
        let record = kernel.cas().store(json.as_bytes(), CLIP_MIME).unwrap();
        let stamp = epoch_ns();
        let lead = Duration::from_secs(60);
        kernel.block_flows().publish(BlockFlow::RenderCue {
            context_id,
            cue: RenderCue {
                mime: CLIP_MIME.into(),
                payload: CuePayload::Cas(record.clone()),
                lead,
                epoch_ns: stamp,
                onset_beat: None,
            },
        });
        let clip = recv_cue(&mut events, context_id).await;
        assert_eq!(clip.mime, CLIP_MIME);
        assert_eq!(clip.epoch_ns, stamp);
        assert_eq!(clip.lead, lead);
        assert!(matches!(&clip.payload, CuePayload::Cas(hash) if hash == &record));
        let received_at = Instant::now();
        let received_ns = epoch_ns();
        let deadline = received_at + lead.saturating_sub(Duration::from_nanos(received_ns.saturating_sub(stamp)));
        dispatch_render_cue(&clip, received_at, received_ns, connected, config, Some(&scheduler), prefetch);

        let result = async {
            for (hash, is_record) in [(record, true), (media, false)] {
                let outcome = tokio::time::timeout(Duration::from_secs(15), outcomes.recv())
                    .await.expect("cold clip produced a prefetch outcome").expect("prefetch channel open");
                assert_eq!(outcome.hash, hash);
                assert!(match &outcome.kind {
                    PrefetchKind::ClipRecord { stamped: true, .. } => is_record,
                    PrefetchKind::ClipMedia { stamped: true, .. } => !is_record,
                    _ => false,
                }, "resolve the stamped record before its stamped media");
                let failure = outcome.result.as_ref().err().cloned();
                handle_prefetch_outcome(outcome, Instant::now(), connected, config, Some(&scheduler), prefetch);
                if let Some(error) = failure {
                    assert!(commands.is_empty(), "a failed fetch must not schedule playback");
                    return Err(error);
                }
                if is_record {
                    assert!(commands.is_empty(), "a clip record alone must not schedule playback");
                }
            }
            match commands.try_recv().expect("resolved clip schedules playback") {
                SchedulerCmd::PlayAt { bytes, deadline: at, src_offset, src_len, gain_db } => {
                    assert_eq!(bytes, wav);
                    assert_eq!(at, deadline);
                    assert_eq!(src_offset, Some(Duration::from_millis(10)));
                    assert_eq!(src_len, Some(Duration::from_millis(20)));
                    assert_eq!(gain_db, -6.0);
                }
                cmd => panic!("stamped clip must schedule PlayAt, got {cmd:?}"),
            }
            assert!(commands.is_empty(), "resolved clip schedules exactly once");
            Ok(())
        }.await;
        drop(events);
        drop(attached);
        drop(root);
        world.shutdown().await;
        result.expect("cold CAS clip must resolve and schedule with only the audio role");
    });
}
