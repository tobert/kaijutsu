//! The audio daemon's connection: `kaijutsu-audio` alone, for a key with the
//! `audio` role. The server grants that role no other RPC subsystem, and
//! grants this one to no other role.

use kaijutsu_cas::ContentHash;
use kaijutsu_types::{BlockId, ContextId, KernelId};
use kaijutsu_wire::parse_block_id;
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::rpc::{
    Identity, PingReply, RpcError, RpcSystemGuard, TrackInfo, bootstrap, parse_identity,
    parse_kernel_id, parse_track_info, refusal_from_capnp, set_trace,
};

/// An audio connection, holding the `AudioWorld` it bootstrapped. Use it
/// within a `tokio::task::LocalSet`.
#[derive(Clone)]
pub struct AudioClient {
    world: crate::audio_capnp::audio_world::Client,
    rpc_guard: RpcSystemGuard,
    /// Kept so the session disconnects cleanly when the last clone drops.
    _ssh_session: std::rc::Rc<crate::ssh::SshClient>,
}

impl AudioClient {
    pub(crate) fn new(
        channel: russh::ChannelStream<russh::client::Msg>,
        ssh: crate::ssh::SshClient,
    ) -> Self {
        let (world, rpc_guard) = bootstrap(
            TokioAsyncReadCompatExt::compat(channel),
            kaijutsu_wire::audio_reader_options(),
        );
        Self { world, rpc_guard, _ssh_session: std::rc::Rc::new(ssh) }
    }

    /// End the RPC task and close its channel, even while clones remain.
    pub fn abort(&self) {
        self.rpc_guard.abort();
    }

    /// The identity the server authenticated this connection as.
    pub async fn whoami(&self) -> Result<Identity, RpcError> {
        let response = self.world.whoami_request().send().promise.await?;
        parse_identity(response.get()?.get_identity()?)
    }

    #[tracing::instrument(skip(self), name = "audio_client.bind_audio")]
    pub async fn bind_audio(&self) -> Result<(AudioHandle, KernelId), RpcError> {
        let mut request = self.world.bind_audio_request();
        set_trace(request.get().init_trace());
        request.get().set_protocol_major(kaijutsu_types::PROTOCOL_MAJOR);
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let kernel_id = parse_kernel_id(reader.get_kernel_id()?)?;
        Ok((AudioHandle { audio: reader.get_audio()? }, kernel_id))
    }
}

/// Largest range accepted by `AudioCasReader.read` over the wire.
pub const MAX_AUDIO_CAS_CHUNK_BYTES: u32 = 256 * 1024;

/// Classify a lost audio RPC connection without treating a refusal or an
/// unimplemented method as retryable.
pub fn is_audio_rpc_disconnected(error: &RpcError) -> bool {
    match error {
        RpcError::Capnp(error) => error.kind == capnp::ErrorKind::Disconnected,
        RpcError::NotConnected | RpcError::CapabilityLost => true,
        _ => false,
    }
}

/// A reader for one admitted object on the owning `AudioClient` connection.
/// Like `AudioHandle`, keep it on the client's `LocalSet`.
pub struct AudioCasReader {
    reader: crate::audio_capnp::audio_cas_reader::Client,
    hash: ContentHash,
    size: u64,
}

impl AudioCasReader {
    pub fn len(&self) -> u64 { self.size }

    pub fn is_empty(&self) -> bool { self.size == 0 }

    /// Read exactly `len` bytes. A read cannot go past the size reported by
    /// `open_cas`; an empty object needs no range request.
    pub async fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, RpcError> {
        let mut req = self.reader.read_request();
        let mut params = req.get();
        params.set_offset(offset);
        params.set_length(len);
        set_trace(params.init_trace());
        let response = req.send().promise.await?;
        let out = response.get()?;
        if let Some(kind) = kaijutsu_wire::parse_vfs_error_kind(out.get_error()?) {
            return Err(RpcError::Vfs { kind, path: self.hash.to_string() });
        }
        let bytes = out.get_data()?;
        if bytes.len() != len as usize || !(1..=MAX_AUDIO_CAS_CHUNK_BYTES).contains(&len)
            || offset.checked_add(u64::from(len)).is_none_or(|end| end > self.size)
        {
            return Err(RpcError::ServerError("invalid audio CAS range reply".into()));
        }
        Ok(bytes.to_vec())
    }
}

/// The bound `Audio` capability.
#[derive(Clone)]
pub struct AudioHandle {
    audio: crate::audio_capnp::audio::Client,
}

impl AudioHandle {
    /// Cheap liveness probe and clock sample; a `kernel_id` mismatch triggers reconnect.
    #[tracing::instrument(skip(self), name = "audio_handle.ping")]
    pub async fn ping(&self) -> Result<PingReply, RpcError> {
        let mut request = self.audio.ping_request();
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        let reader = response.get()?;
        Ok(PingReply {
            kernel_id: parse_kernel_id(reader.get_kernel_id()?)?,
            server_time_ns: reader.get_server_time_ns(),
        })
    }

    /// Every track's live state. Empty when no tracks exist or no beat scheduler is running.
    #[tracing::instrument(skip(self), name = "audio_handle.list_tracks")]
    pub async fn list_tracks(&self) -> Result<Vec<TrackInfo>, RpcError> {
        let mut request = self.audio.list_tracks_request();
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        response.get()?.get_tracks()?.iter().map(|t| parse_track_info(&t)).collect()
    }

    /// Open exactly one CAS object as this authenticated rig. There is no
    /// fallback to a different subsystem when the server lacks `openCas`.
    pub async fn open_cas(&self, hash: &ContentHash) -> Result<AudioCasReader, RpcError> {
        let mut req = self.audio.open_cas_request();
        let mut params = req.get();
        params.set_hash(hash.as_str());
        set_trace(params.init_trace());
        let response = req.send().promise.await?;
        let out = response.get()?;
        if let Some(kind) = kaijutsu_wire::parse_vfs_error_kind(out.get_error()?) {
            return Err(RpcError::Vfs { kind, path: hash.to_string() });
        }
        Ok(AudioCasReader { reader: out.get_reader()?, hash: hash.clone(), size: out.get_size() })
    }

    /// Read one audio-allowed config or CAS file (`Audio.readAudioConfig`).
    #[tracing::instrument(skip(self), name = "audio_handle.read_audio_config")]
    pub async fn read_audio_config(&self, path: &str) -> Result<Vec<u8>, RpcError> {
        let mut req = self.audio.read_audio_config_request();
        req.get().set_path(path);
        set_trace(req.get().init_trace());
        let resp = req.send().promise.await?;
        let reader = resp.get()?;
        if let Some(kind) = kaijutsu_wire::parse_vfs_error_kind(reader.get_error()?) {
            return Err(RpcError::Vfs {
                kind,
                path: path.to_string(),
            });
        }
        Ok(reader.get_data()?.to_vec())
    }

    /// List and read all MIDI device profile files (`Audio.listMidiProfiles`).
    #[tracing::instrument(skip(self), name = "audio_handle.list_midi_profiles")]
    pub async fn list_midi_profiles(&self) -> Result<Vec<(String, String)>, RpcError> {
        let mut req = self.audio.list_midi_profiles_request();
        set_trace(req.get().init_trace());
        let resp = req.send().promise.await?;
        let list = resp.get()?.get_profiles()?;
        let mut out = Vec::with_capacity(list.len() as usize);
        for item in list.iter() {
            out.push((
                item.get_name()?.to_string()?,
                item.get_content()?.to_string()?,
            ));
        }
        Ok(out)
    }

    /// Subscribe to `kaijutsu-audio` (`audio.capnp:AudioEvents`) cues, beat sync,
    /// and MIDI exchange callbacks.
    pub async fn subscribe_audio_events(
        &self,
        callback: crate::audio_capnp::audio_events::Client,
        instance: &str,
    ) -> Result<(), RpcError> {
        let mut req = self.audio.subscribe_audio_events_request();
        req.get().set_callback(callback);
        req.get().set_instance(instance);
        req.send().promise.await?;
        Ok(())
    }

    /// Register as the audio daemon for node `config.nick`, serving the
    /// kernel's requests on the bounded `audio_tx` channel.
    #[tracing::instrument(skip(self, config, audio_tx), name = "audio_handle.attach_audio_node")]
    pub async fn attach_audio_node(
        &self,
        config: &crate::actor::PeerConfig,
        audio_tx: tokio::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>,
    ) -> Result<crate::actor::PeerAttachResult, RpcError> {
        let commands_client: crate::audio_capnp::audio_node_commands::Client =
            capnp_rpc::new_client(AudioNodeCommandsImpl { tx: audio_tx });

        let mut request = self.audio.attach_audio_node_request();
        {
            let mut p = request.get();
            p.set_node(&config.nick);
            p.set_instance(&config.instance);
            p.set_commands(commands_client);
        }

        let response = request.send().promise.await?;
        let info = response.get()?.get_info()?;
        Ok(crate::actor::PeerAttachResult {
            nick: info.get_nick()?.to_string()?,
        })
    }

    /// Commit a captured-MIDI batch (`MIDI_CAPTURE_MIME` JSON); the kernel quantizes it to the
    /// attached track's grid and returns the score-context block id.
    #[tracing::instrument(skip(self, payload), name = "audio_handle.commit_capture")]
    pub async fn commit_capture(
        &self,
        context_id: ContextId,
        mime: &str,
        payload: &[u8],
    ) -> Result<BlockId, RpcError> {
        let mut request = self.audio.commit_capture_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_mime(mime);
        request.get().set_payload(payload);
        request.get().set_cas_hash("");
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        match response.get()?.get_outcome()?.which()? {
            crate::audio_capnp::commit_capture_outcome::Ok(block_id) => {
                parse_block_id(&block_id?).map_err(RpcError::from)
            }
            crate::audio_capnp::commit_capture_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Ship a local clock reference (~2 Hz); the kernel slaves the track when its clock is `modeled`.
    #[tracing::instrument(skip(self), name = "audio_handle.report_clock_estimate")]
    pub async fn report_clock_estimate(
        &self,
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.audio.report_clock_estimate_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_beat(beat);
        request.get().set_tempo_bps(tempo_bps);
        request.get().set_epoch_ns(epoch_ns);
        request.get().set_source(source);
        set_trace(request.get().init_trace());
        request.send().promise.await?;
        Ok(())
    }

    /// Report a profile-matched MIDI device's presence (`present = false` on unplug). Not context-scoped.
    #[tracing::instrument(skip(self, ports), name = "audio_handle.report_midi_presence")]
    pub async fn report_midi_presence(
        &self,
        device: &str,
        present: bool,
        backend: &str,
        ports: &[(String, String)],
        epoch_ns: u64,
        sink_host: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.audio.report_midi_presence_request();
        {
            let mut p = request.get();
            p.set_device(device);
            p.set_present(present);
            p.set_backend(backend);
            p.set_epoch_ns(epoch_ns);
            // Provenance for display ("live on harbor"), not identity: the
            // kernel keys reaping on the connection this call rides.
            p.set_sink_host(sink_host);
            let mut list = p.init_ports(ports.len() as u32);
            for (i, (name, address)) in ports.iter().enumerate() {
                let mut entry = list.reborrow().get(i as u32);
                entry.set_name(name);
                entry.set_address(address);
            }
        }
        set_trace(request.get().init_trace());
        request.send().promise.await?;
        Ok(())
    }

    /// Report an audio daemon's inventory JSON (projected at `/run/audio/<node-dir>/inventory.json`).
    #[tracing::instrument(skip(self, report), name = "audio_handle.report_audio_inventory")]
    pub async fn report_audio_inventory(
        &self,
        node: &str,
        revision: u64,
        observed_epoch_ns: u64,
        report: &[u8],
    ) -> Result<(), RpcError> {
        let mut request = self.audio.report_audio_inventory_request();
        {
            let mut p = request.get();
            p.set_node(node);
            p.set_revision(revision);
            p.set_observed_epoch_ns(observed_epoch_ns);
            p.set_report(report);
        }
        request.send().promise.await?;
        Ok(())
    }
}

/// Client-side `AudioNodeCommands` Cap'n Proto server (`!Send`, runs in `spawn_local`).
/// Forwards the kernel's requests without parking this RPC task on a full queue.
struct AudioNodeCommandsImpl {
    tx: tokio::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>,
}

impl crate::audio_capnp::audio_node_commands::Server for AudioNodeCommandsImpl {
    async fn request(
        self: capnp::capability::Rc<Self>,
        params: crate::audio_capnp::audio_node_commands::RequestParams,
        mut results: crate::audio_capnp::audio_node_commands::RequestResults,
    ) -> Result<(), capnp::Error> {
        let action = params
            .get()?
            .get_action()?
            .to_str()
            .unwrap_or_default()
            .to_string();
        let keep_read = action == "keep_read";
        let request_params = params.get()?.get_params()?.to_vec();

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let invocation = crate::actor::AudioNodeInvocation {
            action,
            params: request_params,
            reply: reply_tx,
        };

        use tokio::sync::mpsc::error::TrySendError;
        self.tx.try_send(invocation).map_err(|error| match error {
            TrySendError::Full(_) => capnp::Error::failed("audio node handler queue is full".into()),
            TrySendError::Closed(_) => capnp::Error::failed("audio node handler disconnected".into()),
        })?;

        // Bounded wait: a stalled handler must not hang the kernel's request.
        let response = tokio::time::timeout(
            crate::constants::AUDIO_NODE_REQUEST_TIMEOUT,
            reply_rx,
        )
        .await
        .map_err(|_| {
            capnp::Error::failed(format!(
                "audio node request timed out after {}s waiting for the daemon",
                crate::constants::AUDIO_NODE_REQUEST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|_| capnp::Error::failed("audio node handler dropped reply".into()))?;

        match response {
            Ok(data) if keep_read && data.len() > 256 * 1024 => {
                Err(capnp::Error::failed("audio keep_read reply exceeds 256 KiB".into()))
            }
            Ok(data) => {
                results.get().set_result(&data);
                Ok(())
            }
            Err(e) => Err(capnp::Error::failed(e)),
        }
    }
}
