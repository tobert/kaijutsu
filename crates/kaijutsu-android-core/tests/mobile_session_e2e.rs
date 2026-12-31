//! End-to-end tests driving `MobileSession` against an ephemeral in-process
//! `kaijutsu-server` over real SSH + Cap'n Proto RPC.

use kaijutsu_android_core::{
    AudioOutputEvent, MobileConnectConfig, MobileConnectionState, MobileSession, OUTPUT_CHANNELS,
    OUTPUT_SAMPLE_RATE, generate_ed25519_keypair,
};
use kaijutsu_audio::{CuePayload, RENDER_FLUSH_MIME, RenderCue};
use kaijutsu_cas::ContentStore;
use kaijutsu_kernel::BlockFlow;
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use russh::keys::PublicKey;

fn synth_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Stand up an ephemeral kernel with a freshly generated phone keypair
/// registered in `auth.db`, then verify:
/// 1. TOFU via app-private `known_hosts` learns and authenticates over SSH.
/// 2. `list_contexts` and `refresh_transcript` hydrate without triggering
///    `fresh_public_replies` on existing history.
/// 3. `suspend()` parks cleanly in `Suspended` and `resume()` reconnects.
/// 4. `execute_kj` runs against the connected root console.
#[test]
fn mobile_session_roundtrip_tofu_suspend_and_resume() {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let known_hosts_path = temp.path().join("app-private/known_hosts");

    // 1. Generate an on-device phone keypair just like Android first launch.
    let phone_kp = generate_ed25519_keypair("pixel11-test").expect("generate keypair");
    let phone_pub = PublicKey::from_openssh(&phone_kp.public_key_openssh).expect("parse pubkey");

    // 2. Start an ephemeral server in a background thread.
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let auth_path_srv = auth_path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let amy_id = kaijutsu_kernel::KernelDb::open(&db_path)
                .unwrap()
                .get_character_by_name("ann")
                .unwrap()
                .expect("ann root character")
                .principal_id;

            let auth = AuthDb::open(&auth_path_srv).unwrap();
            let fingerprint = auth
                .add_key(amy_id, &phone_pub, Some("pixel11-test"))
                .unwrap();
            auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::User)
                .unwrap();
            drop(auth);
            config.auth_db_path = Some(auth_path_srv);

            let (k_tx, k_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                let _ = SshServer::new(config)
                    .run_on_listener_with_kernel_sink(listener, k_tx)
                    .await;
            });
            let _kernel = k_rx.await.unwrap();
            addr_tx.send(addr).unwrap();
            std::future::pending::<()>().await;
        });
    });

    let addr = addr_rx.recv().expect("server address");

    // 3. Connect MobileSession using the phone key and app-private known_hosts.
    let session = MobileSession::connect(MobileConnectConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "ann".into(),
        private_key_openssh: phone_kp.private_key_openssh,
        known_hosts_path: Some(known_hosts_path.display().to_string()),
        cas_cache_dir: Some(temp.path().join("cas-cache").display().to_string()),
        pinned_fingerprint: None,
        insecure: false,
        surface_instance: None,
        surface_label: None,
    })
    .expect("spawn MobileSession");

    let state = session
        .wait_connected(10_000)
        .expect("wait_connected succeeds");
    match state {
        MobileConnectionState::Connected {
            principal_name, ..
        } => {
            assert_eq!(principal_name.as_deref(), Some("ann"));
        }
        other => panic!("expected Connected, got {other:?}"),
    }
    assert!(
        known_hosts_path.exists(),
        "TOFU must persist server host key in app-private known_hosts"
    );

    // 4. List contexts and hydrate transcript baseline (never speaks history).
    let contexts = session.list_contexts().expect("list_contexts");
    let root = contexts
        .iter()
        .find(|c| c.is_root_console)
        .expect("root console present");
    let snap = session
        .refresh_transcript(&root.context_id, false)
        .expect("refresh_transcript");
    assert!(
        snap.fresh_public_replies.is_empty(),
        "initial baseline attach must never emit spoken replies"
    );

    // 5. Quick `kj` works over the mobile session.
    let kj_res = session
        .execute_kj(&root.context_id, vec!["whoami".into()])
        .expect("execute_kj whoami");
    assert!(kj_res.ok, "kj whoami should succeed: {}", kj_res.message);

    // 6. Ledger listing works (empty on fresh kernel).
    let asks = session.list_asks(false).expect("list_asks");
    assert!(asks.is_empty());

    // 7. Suspend (Android background) parks cleanly, then resume reconnects.
    session.suspend().expect("suspend");
    assert_eq!(session.connection_state(), MobileConnectionState::Suspended);

    session.resume().expect("resume");
    let resumed = session.wait_connected(10_000).expect("reconnect on resume");
    assert!(
        matches!(resumed, MobileConnectionState::Connected { .. }),
        "expected Connected after resume, got {resumed:?}"
    );
}

#[test]
fn pocket_audio_monitor_receives_live_cues_and_resolves_cas_clips() {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let known_hosts_path = temp.path().join("app-private/known_hosts");
    let cas_cache_dir = temp.path().join("app-private/cas");

    let phone_kp = generate_ed25519_keypair("pixel11-audio-test").expect("generate keypair");
    let phone_pub = PublicKey::from_openssh(&phone_kp.public_key_openssh).expect("parse pubkey");

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let auth_path_srv = auth_path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let amy_id = kaijutsu_kernel::KernelDb::open(&db_path)
                .unwrap()
                .get_character_by_name("ann")
                .unwrap()
                .expect("ann root character")
                .principal_id;

            let auth = AuthDb::open(&auth_path_srv).unwrap();
            let fingerprint = auth
                .add_key(amy_id, &phone_pub, Some("pixel11-audio-test"))
                .unwrap();
            auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::User)
                .unwrap();
            drop(auth);
            config.auth_db_path = Some(auth_path_srv);

            let (k_tx, k_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                let _ = SshServer::new(config)
                    .run_on_listener_with_kernel_sink(listener, k_tx)
                    .await;
            });
            let kernel = k_rx.await.unwrap();
            ready_tx.send((addr, kernel)).unwrap();
            std::future::pending::<()>().await;
        });
    });

    let (addr, kernel) = ready_rx.recv().expect("server addr + kernel");
    let session = MobileSession::connect(MobileConnectConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "ann".into(),
        private_key_openssh: phone_kp.private_key_openssh,
        known_hosts_path: Some(known_hosts_path.display().to_string()),
        cas_cache_dir: Some(cas_cache_dir.display().to_string()),
        pinned_fingerprint: None,
        insecure: false,
        surface_instance: Some("test-stand-1".into()),
        surface_label: Some("Test Stand Tablet".into()),
    })
    .expect("spawn MobileSession");

    let state = session.wait_connected(10_000).expect("connect");
    assert!(matches!(state, MobileConnectionState::Connected { .. }));

    let contexts = session.list_contexts().expect("list_contexts");
    let root_id = kaijutsu_types::ContextId::parse(&contexts[0].context_id).unwrap();

    // 1. Store a 16 kHz mono WAV clip (50 ms = 800 samples) in kernel CAS.
    let wav = synth_mono_wav(16_000, &vec![12_000i16; 800]);
    let cas_hash = kernel.kernel.cas().store(&wav, "audio/wav").expect("store wav in CAS");

    // 2. While monitor is OFF (default), RenderCues are ignored.
    assert!(!session.audio_monitor_status().enabled);
    kernel.kernel.block_flows().publish(BlockFlow::RenderCue {
        context_id: root_id,
        cue: RenderCue::now_inline("audio/wav", wav.clone()),
    });
    assert!(
        session.poll_audio_event(250).is_none(),
        "disabled audio monitor must not emit cues"
    );

    // 3. Explicit tap-to-play CAS fetch works even while live monitor is OFF!
    let fetched = session
        .fetch_cas_audio(&cas_hash.to_string(), Some("Audio · 0.05 s"))
        .expect("fetch_cas_audio over SFTP");
    match fetched {
        AudioOutputEvent::PlayPcm {
            delay_ms,
            sample_rate,
            channels,
            label,
            pcm16_le,
        } => {
            assert_eq!(delay_ms, 0);
            assert_eq!(sample_rate, OUTPUT_SAMPLE_RATE);
            assert_eq!(channels, OUTPUT_CHANNELS);
            assert_eq!(label, "Audio · 0.05 s");
            assert_eq!(pcm16_le.len(), 2400 * 4);
        }
        other => panic!("expected PlayPcm from fetch_cas_audio, got {other:?}"),
    }

    // 4. Arm live monitor -> inline WAV cue, CAS WAV cue, and Flush all arrive.
    session.set_audio_monitor_enabled(true);
    kernel.kernel.block_flows().publish(BlockFlow::RenderCue {
        context_id: root_id,
        cue: RenderCue::now_inline("audio/wav", wav.clone()),
    });
    match session.poll_audio_event(3_000) {
        Some(AudioOutputEvent::PlayPcm {
            sample_rate,
            channels,
            pcm16_le,
            ..
        }) => {
            assert_eq!(sample_rate, OUTPUT_SAMPLE_RATE);
            assert_eq!(channels, OUTPUT_CHANNELS);
            assert_eq!(pcm16_le.len(), 2400 * 4);
        }
        other => panic!("expected inline PlayPcm cue, got {other:?}"),
    }

    kernel.kernel.block_flows().publish(BlockFlow::RenderCue {
        context_id: root_id,
        cue: RenderCue {
            mime: "audio/wav".into(),
            payload: CuePayload::Cas(cas_hash),
            lead: std::time::Duration::ZERO,
            epoch_ns: 0,
            onset_beat: None,
        },
    });
    match session.poll_audio_event(3_000) {
        Some(AudioOutputEvent::PlayPcm { pcm16_le, .. }) => {
            assert_eq!(pcm16_le.len(), 2400 * 4);
        }
        other => panic!("expected CAS PlayPcm cue, got {other:?}"),
    }

    kernel.kernel.block_flows().publish(BlockFlow::RenderCue {
        context_id: root_id,
        cue: RenderCue::now_inline(RENDER_FLUSH_MIME, Vec::new()),
    });
    assert_eq!(
        session.poll_audio_event(3_000),
        Some(AudioOutputEvent::Flush),
        "RENDER_FLUSH_MIME must emit Flush"
    );

    // 5. Raw CAS media fetch works over the same shared SFTP resolver (e.g. PNG image).
    let png = kaijutsu_android_core::render_abc_to_png(
        "X:1\nT:E2E\nM:4/4\nK:C\nCDEF GABC|\n",
        640,
    )
    .expect("engrave PNG");
    let img_hash = kernel
        .kernel
        .cas()
        .store(&png, "image/png")
        .expect("store png in CAS");
    let fetched_png = session
        .fetch_cas_bytes(&img_hash.to_string())
        .expect("fetch_cas_bytes png");
    assert_eq!(fetched_png, png);

    // 6. BeatSync updates MobileSession::beat_state and telemetry reports hardware latency + CAS counters.
    kernel.kernel.block_flows().publish(BlockFlow::BeatSync {
        context_id: root_id,
        beat_ref: kaijutsu_audio::BeatRef::new(12.0, 128.0 / 60.0),
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut beat_seen = session.beat_state();
    while !beat_seen.active && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
        beat_seen = session.beat_state();
    }
    assert!(beat_seen.active, "BeatSync must activate beat_state");
    assert!((beat_seen.bpm - 128.0).abs() < 0.5, "expected ~128 BPM, got {}", beat_seen.bpm);

    session.update_audio_telemetry(
        "bluetooth_a2dp".into(),
        188,
        "audio_timestamp".into(),
        10,
        60,
        0,
    );
    let tel = session.stand_telemetry("Pixel Tablet", "music_stand");
    assert_eq!(tel.audio_route, "bluetooth_a2dp");
    assert_eq!(tel.measured_latency_ms, 188);
    assert!(tel.beat_active);
    assert!(tel.cas_misses >= 1);

    // 7. Record Clip upload: grant `operator` on the root console (matching
    //    `assets/defaults/rc/person/create/S10-binding.kai`), then verify:
    //    SFTP staging -> `kj cas put` -> `/tmp` cleanup ->
    //    `(Role::Asset, BlockKind::Text, ContentType::Media)` block ->
    //    transcript projection as audio chip (NOT CasImage) -> audio frame sniffing.
    {
        let mut binding = kaijutsu_kernel::mcp::ContextToolBinding::new();
        binding.grant(kaijutsu_kernel::mcp::Capability::Operator);
        kernel
            .kernel_db
            .lock()
            .upsert_context_binding(root_id, &binding)
            .expect("grant operator on root console");
    }
    let clip_wav = synth_mono_wav(16_000, &vec![4_000i16; 8_000]); // 0.5 s mono WAV
    let before_save_blocks = kernel
        .documents
        .block_snapshots(root_id)
        .expect("blocks before save");
    // Save (`trigger_turn = false`) stores in kernel CAS ONLY — zero blocks
    // authored into the conversation context so a saved clip can NEVER leak
    // into later model hydration.
    let saved_wav = session
        .upload_audio_clip(&root_id.to_string(), &clip_wav, None, false)
        .expect("upload_audio_clip save-only succeeds");
    assert!(saved_wav.send_outcome.is_none());
    assert!(
        saved_wav.asset_block_id.is_empty(),
        "Save must not author a conversation asset block"
    );
    let after_save_blocks = kernel
        .documents
        .block_snapshots(root_id)
        .expect("blocks after save");
    assert_eq!(
        before_save_blocks.len(),
        after_save_blocks.len(),
        "Save must not add any block to the target conversation context"
    );
    let saved_wav_hash: kaijutsu_cas::ContentHash =
        saved_wav.hash.parse().expect("valid 32-hex hash");
    assert!(
        kernel
            .kernel
            .cas()
            .inspect(&saved_wav_hash)
            .expect("cas inspect")
            .is_some(),
        "Saved WAV must be durable in kernel CAS"
    );

    // Same isolation guarantee for Save on Standard MIDI File (`.mid`).
    let sample_smf: Vec<u8> = vec![
        b'M', b'T', b'h', b'd', 0, 0, 0, 6, 0, 0, 0, 1, 0x01, 0xE0, // MThd: fmt 0, 1 track, 480 ppqn
        b'M', b'T', b'r', b'k', 0, 0, 0, 12, // MTrk (12 bytes)
        0x00, 0x90, 60, 100, // C4 note on
        0x60, 0x80, 60, 0,   // C4 note off
        0x00, 0xFF, 0x2F, 0x00, // End of track
    ];
    let saved_midi = session
        .upload_midi_clip(&root_id.to_string(), &sample_smf, 500, None, false)
        .expect("upload_midi_clip save-only succeeds");
    assert!(saved_midi.send_outcome.is_none());
    assert!(saved_midi.asset_block_id.is_empty());
    assert_eq!(
        kernel.documents.block_snapshots(root_id).expect("blocks after midi save").len(),
        before_save_blocks.len(),
        "MIDI Save must not leak any block into the conversation context"
    );

    // Send (`trigger_turn = true`) authors the Asset block + derived summary prompt.
    let sent_midi = session
        .upload_midi_clip(
            &root_id.to_string(),
            &sample_smf,
            500,
            Some("[MIDI clip · RD-2000 · 0.5s · 1 note] C4"),
            true,
        )
        .expect("upload_midi_clip send succeeds");
    assert!(sent_midi.send_outcome.is_some());
    assert!(!sent_midi.asset_block_id.is_empty());

    // Send (`trigger_turn = true`) for audio also authors the Asset block + caption prompt.
    let uploaded = session
        .upload_audio_clip(&root_id.to_string(), &clip_wav, Some("hummed riff"), true)
        .expect("upload_audio_clip succeeds end-to-end");
    assert!(uploaded.send_outcome.is_some());
    assert_eq!(uploaded.duration_ms, 500);
    assert_eq!(uploaded.bytes, clip_wav.len());
    assert!(!uploaded.asset_block_id.is_empty());

    // Kernel CAS holds the exact bytes with MIME `audio/wav`.
    let cas_hash: kaijutsu_cas::ContentHash = uploaded.hash.parse().expect("valid 32-hex hash");
    let record = kernel
        .kernel
        .cas()
        .inspect(&cas_hash)
        .expect("cas inspect")
        .expect("cas object present");
    assert_eq!(record.mime_type, "audio/wav");
    assert_eq!(record.size_bytes as usize, clip_wav.len());

    // Transcript projects the uploaded `ContentType::Media` block as an audio
    // play chip rather than a broken raster image card.
    let snap = session
        .refresh_transcript(&root_id.to_string(), true)
        .expect("refresh_transcript after clip upload");
    let asset_block = snap
        .blocks
        .iter()
        .find(|b| b.id == uploaded.asset_block_id)
        .expect("uploaded asset block present in transcript");
    assert!(
        asset_block.audio_clips.iter().any(|c| c.hash == uploaded.hash),
        "audio asset block must surface a playable audio chip: {:?}",
        asset_block
    );
    assert!(
        asset_block.visuals.is_empty(),
        "audio asset block must NOT surface a CasImage visual: {:?}",
        asset_block.visuals
    );

    // `fetch_cas_media_frame` identifies audio magic bytes as `MEDIA_FRAME_AUDIO`.
    let media_frame = session.fetch_cas_media_frame(&uploaded.hash);
    assert_eq!(media_frame.first().copied(), Some(kaijutsu_android_core::MEDIA_FRAME_AUDIO));
    assert_eq!(&media_frame[1..], b"audio/wav");

    // Replaying the uploaded clip succeeds straight from local CAS cache.
    let replayed = session
        .fetch_cas_audio(&uploaded.hash, Some("Hummed riff"))
        .expect("replay uploaded clip");
    assert!(matches!(replayed, AudioOutputEvent::PlayPcm { .. }));
}
