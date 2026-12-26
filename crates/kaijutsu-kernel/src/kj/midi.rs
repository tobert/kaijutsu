//! `kj midi` — read MIDI device profiles (`/config/midi/devices/<name>`) and emit raw MIDI.
//!
//! `send` and `panic` publish [`RenderCue`]s on `BlockFlow` addressed by device name;
//! attached sinks resolve the port. Presence (`live` / `absent` / `unknown` in
//! [`crate::midi_presence::MidiPresenceStore`]) warns on `send`/`panic` without gating,
//! and gates `identify` (which routes an exchange round-trip to the reporting sink).
//! Channels are 1–16 at the CLI surface (`channel - 1` on the wire).
//!
//! Music authority: a `listen` grant opens only `list`/`ls` over runtime
//! presence, without reading profile files. `show`, `send`, `identify` and
//! `panic` require `house`; a listener never reaches a VFS read, a host path,
//! a sink exchange, or a published cue.

use clap::{Parser, Subcommand};
use kaijutsu_audio::{CuePayload, MIDI_CONTROL_MIME, MidiControl, MidiControlEvent, RenderCue};
use kaijutsu_types::ContentType;
use kaijutsu_types::paths::{MIDI_ROOT, midi_device_path};

use crate::flows::BlockFlow;
use crate::mcp::Capability;
use crate::midi_exchange::DEFAULT_EXCHANGE_TIMEOUT_MS;

use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult, clap_help_for};

#[derive(Parser, Debug)]
#[command(
    name = "midi",
    about = "MIDI device profiles (/config/midi/devices/<name>) and raw emit at a named device",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct MidiArgs {
    #[command(subcommand)]
    command: MidiCommand,
}

#[derive(Subcommand, Debug)]
enum MidiCommand {
    /// List known device profiles (name + title pulled from the doc).
    #[command(alias = "ls")]
    List,
    /// Print one device's profile document.
    #[command(alias = "cat")]
    Show {
        /// Device name (e.g. minibrute) or full /config/midi/devices path
        name: String,
        /// Emit only the stored document without a path or length header
        #[arg(long)]
        raw: bool,
    },
    /// Emit raw MIDI at a named device (the sink resolves the port).
    Send {
        /// Device name (a profile key under /config/midi/devices)
        device: String,
        #[command(subcommand)]
        message: SendMessage,
        /// Target context: . (default) | <label> | <hex prefix>.
        #[arg(long, short = 'c', global = true)]
        context: Option<String>,
    },
    /// Ask a device what it is (universal MIDI Identity Request) and record
    /// the answer in /run/midi/<device>.
    Identify {
        /// Device name (a profile key under /config/midi/devices)
        device: String,
        /// How long the sink waits for the device's reply, in milliseconds
        #[arg(long, default_value_t = DEFAULT_EXCHANGE_TIMEOUT_MS)]
        timeout_ms: u32,
    },
    /// Send all-notes-off and all-sound-off on all 16 channels of `<device>`,
    /// or of every live device when omitted.
    Panic {
        /// Device name; omit to silence every live device
        device: Option<String>,
        /// Target context: . (default) | <label> | <hex prefix>
        #[arg(long, short = 'c')]
        context: Option<String>,
    },
}

// The raw message grammar of `kj midi send <device> ...`.
#[derive(Subcommand, Debug)]
enum SendMessage {
    /// Note On, optionally gated by a scheduled Note Off.
    Note {
        /// MIDI channel, 1-16 (front-panel numbering)
        channel: u8,
        /// Note number, 0-127 (60 = middle C)
        note: u8,
        /// Velocity, 0-127
        velocity: u8,
        /// Send the matching Note Off this many milliseconds later. Omit to
        /// sustain until stopped (or `kj midi panic`).
        #[arg(long)]
        off_ms: Option<u64>,
    },
    /// Control Change.
    Cc {
        /// MIDI channel, 1-16
        channel: u8,
        /// Controller number, 0-127
        controller: u8,
        /// Value, 0-127
        value: u8,
    },
    /// Program Change.
    Pc {
        /// MIDI channel, 1-16
        channel: u8,
        /// Program number, 0-127 (raw MIDI numbering; gear that prints 1-128 on
        /// its panel is one higher than this)
        program: u8,
    },
    /// Send System Exclusive (SysEx) bytes without waiting for a reply.
    Sysex {
        /// Hex bytes (`f07e7f0601f7`; spaces, commas, and `0x` prefixes are
        /// accepted) or `@<path>` to read a raw `.syx` file. Multiple
        /// concatenated `F0...F7` messages are split and sent in order.
        data: String,
    },
}

/// What a caller's loadout opens on `kj midi`.
#[derive(Clone, Copy)]
enum MidiAccess {
    /// Privileged callers, live roots and `house`: every midi verb.
    Full,
    /// `listen`: passive runtime inventory (`list`/`ls`) only.
    Inventory,
    /// No grant reaches `kj midi`.
    Closed,
}

// ── message composition (pure) ───────────────────────────────────────────────

/// Surface channel (1-16) to wire nibble (0-15).
fn wire_channel(channel: u8) -> Result<u8, String> {
    match channel {
        1..=16 => Ok(channel - 1),
        _ => Err(format!(
            "channel {channel} out of range — MIDI channels are 1-16 at this surface \
             (the wire byte is channel-1)"
        )),
    }
}

/// Validate a 7-bit MIDI data byte (values >= 0x80 are status bytes on the wire).
fn data_byte(name: &str, value: u8) -> Result<u8, String> {
    match value {
        0..=127 => Ok(value),
        _ => Err(format!("{name} {value} out of range (0-127)")),
    }
}

/// Compose a `send` message into wire events (gated `Note` puts On and Off in one cue).
fn compose_send(message: &SendMessage) -> Result<Vec<MidiControlEvent>, String> {
    Ok(match message {
        SendMessage::Note { channel, note, velocity, off_ms } => {
            let ch = wire_channel(*channel)?;
            let note = data_byte("note", *note)?;
            let velocity = data_byte("velocity", *velocity)?;
            let mut events = vec![MidiControlEvent::now(&[0x90 | ch, note, velocity])];
            if let Some(ms) = off_ms {
                events.push(MidiControlEvent::new(*ms, &[0x80 | ch, note, 0]));
            }
            events
        }
        SendMessage::Cc { channel, controller, value } => {
            let ch = wire_channel(*channel)?;
            let controller = data_byte("controller", *controller)?;
            let value = data_byte("value", *value)?;
            vec![MidiControlEvent::now(&[0xB0 | ch, controller, value])]
        }
        SendMessage::Pc { channel, program } => {
            let ch = wire_channel(*channel)?;
            let program = data_byte("program", *program)?;
            vec![MidiControlEvent::now(&[0xC0 | ch, program])]
        }
        SendMessage::Sysex { data } => sysex_messages(data)?
            .iter()
            .map(|m| MidiControlEvent::now(m))
            .collect(),
    })
}

fn describe_send(message: &SendMessage) -> String {
    match message {
        SendMessage::Note { channel, note, velocity, off_ms } => match off_ms {
            Some(ms) => format!("note {note} vel {velocity} ch {channel} ({ms}ms gate)"),
            None => format!("note {note} vel {velocity} ch {channel} (no note-off)"),
        },
        SendMessage::Cc { channel, controller, value } => {
            format!("cc {controller} = {value} ch {channel}")
        }
        SendMessage::Pc { channel, program } => format!("program change {program} ch {channel}"),
        SendMessage::Sysex { data } => match data.strip_prefix('@') {
            Some(path) => format!("sysex from {path}"),
            None => format!("sysex ({} hex chars)", data.len()),
        },
    }
}

/// All-notes-off (CC 123) then all-sound-off (CC 120) across all 16 channels.
fn panic_messages() -> Vec<MidiControlEvent> {
    let mut events = Vec::with_capacity(32);
    for ch in 0..16u8 {
        events.push(MidiControlEvent::now(&[0xB0 | ch, 123, 0]));
        events.push(MidiControlEvent::now(&[0xB0 | ch, 120, 0]));
    }
    events
}

/// Parse `@<path>` (raw `.syx`) or hex text into validated F0..F7 SysEx messages.
fn sysex_messages(spec: &str) -> Result<Vec<Vec<u8>>, String> {
    let bytes = match spec.strip_prefix('@') {
        Some(path) => std::fs::read(path).map_err(|e| format!("sysex file '{path}': {e}"))?,
        None => {
            let normalized: String = spec
                .replace("0x", "")
                .replace("0X", "")
                .chars()
                .filter(|c| !c.is_whitespace() && *c != ',' && *c != ':')
                .collect();
            kaijutsu_audio::midi_control::from_hex(&normalized)
                .map_err(|e| format!("sysex hex: {e}"))?
        }
    };
    split_sysex(&bytes)
}

fn split_sysex(bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if bytes.is_empty() {
        return Err("sysex payload is empty".to_string());
    }
    let mut messages = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    for (i, &b) in bytes.iter().enumerate() {
        match (b, current.as_mut()) {
            (0xF0, None) => current = Some(vec![0xF0]),
            (0xF0, Some(_)) => {
                return Err(format!("sysex: unterminated message — a second F0 at byte {i}"));
            }
            (_, None) => {
                return Err(format!(
                    "sysex: byte {i} is 0x{b:02x}, but a SysEx message must start with F0"
                ));
            }
            (0xF7, Some(msg)) => {
                msg.push(0xF7);
                messages.push(current.take().expect("just matched Some"));
            }
            (b, Some(_)) if b >= 0x80 => {
                return Err(format!(
                    "sysex: byte {i} is 0x{b:02x} — SysEx payload bytes must be 7-bit (00-7F)"
                ));
            }
            (b, Some(msg)) => msg.push(b),
        }
    }
    if current.is_some() {
        return Err("sysex: unterminated message — the stream never reached F7".to_string());
    }
    Ok(messages)
}

fn emit_result(
    device: &str,
    subject: &str,
    messages: usize,
    receivers: usize,
    mut warnings: Vec<String>,
) -> KjResult {
    if receivers == 0 {
        warnings.push(
            "no render sink is attached to this kernel — the cue was published to 0 listeners, \
             so nothing will sound"
                .to_string(),
        );
    }
    let data = serde_json::json!({
        "device": device,
        "subject": subject,
        "messages": messages,
        "receivers": receivers,
        "warnings": warnings,
    });
    let mut message = format!("{device}: {subject} — {messages} message(s), {receivers} sink(s)");
    for w in &warnings {
        message.push_str("\nwarning: ");
        message.push_str(w);
    }
    // Non-ephemeral so models see warnings (e.g. 0 receivers or absent device).
    KjResult::ok_typed_with_data(message, ContentType::Plain, data)
}

fn devices_dir() -> String {
    format!("{MIDI_ROOT}/devices")
}

/// Canonicalize a bare device name or full path to `/config/midi/devices/<name>`.
fn midi_device_canonical(name: &str) -> Result<String, String> {
    let dir = devices_dir();
    let trimmed = name.trim();
    let bare = trimmed
        .strip_prefix(&format!("{dir}/"))
        .unwrap_or(trimmed)
        .trim_matches('/');
    if bare.is_empty() {
        return Err("missing device name (e.g. minibrute)".to_string());
    }
    if bare.contains('/') || bare == ".." || bare == "." {
        return Err(format!(
            "invalid device name '{name}': {dir} is a flat namespace (one document per device)"
        ));
    }
    Ok(midi_device_path(bare))
}

fn presence_label(record: Option<&crate::midi_presence::MidiPresenceRecord>) -> &'static str {
    match record {
        Some(r) if r.present => "live",
        Some(_) => "absent",
        None => "unknown",
    }
}

const BUCKET_PLACEHOLDER_TITLE: &str = "(bucket device — kj midi bucket support not built yet)";

fn doc_title(content: &str) -> String {
    content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(untitled)".to_string())
}

/// The `kj midi` help a `listen` caller sees: only the inventory subcommand,
/// described as the runtime-presence listing it actually is.
fn midi_inventory_help() -> String {
    let mut cmd = super::cached_command::<MidiArgs>()
        .about("MIDI device inventory from runtime presence (listen)")
        .mut_subcommand("list", |sub| {
            sub.about("List devices reported by attached sinks (name and presence)")
        })
        .mut_subcommands(|sub| {
            if sub.get_name() == "list" {
                sub
            } else {
                sub.hide(true)
            }
        });
    cmd.render_help().to_string()
}

impl KjDispatcher {
    fn midi_access(&self, caller: &KjCaller) -> Result<MidiAccess, String> {
        match self.verb_restrictions(caller)? {
            None => Ok(MidiAccess::Full),
            Some(binding) if binding.allows(&Capability::House) => Ok(MidiAccess::Full),
            Some(binding) if binding.allows(&Capability::Listen) => Ok(MidiAccess::Inventory),
            Some(_) => Ok(MidiAccess::Closed),
        }
    }

    fn midi_denial(&self, caller: &KjCaller, verb: &str, cap: Capability) -> KjResult {
        let label = crate::kj::binding::cap_label(&cap);
        match self.require_cap(caller, cap, verb) {
            Err(denied) => denied,
            Ok(()) => KjResult::Err(format!(
                "kj {verb}: denied — this verb requires the '{label}' capability"
            )),
        }
    }

    /// Listener inventory comes from runtime presence only: no VFS read, no
    /// profile titles, no path resolution, so no profile-root symlink or
    /// traversal can be followed.
    async fn midi_listen_list(&self) -> KjResult {
        let mut records = self.kernel().midi_presence().snapshot();
        records.sort_by(|a, b| a.device.cmp(&b.device));
        let data = serde_json::Value::Array(
            records
                .iter()
                .map(|r| {
                    let host = (!r.sink.host.is_empty()).then_some(r.sink.host.as_str());
                    serde_json::json!({
                        "name": r.device.as_str(),
                        "presence": presence_label(Some(r)),
                        "at": r.at_ns,
                        "backend": r.backend.as_str(),
                        "host": host,
                    })
                })
                .collect(),
        );
        if records.is_empty() {
            return KjResult::ok_with_data("(no devices reported)".to_string(), data);
        }
        let width = records.iter().map(|r| r.device.len()).max().unwrap_or(0);
        let pwidth = records.iter().map(|r| presence_label(Some(r)).len()).max().unwrap_or(0);
        let hwidth = records.iter().map(|r| r.sink.host.len()).max().unwrap_or(0);
        let lines: Vec<String> = records
            .iter()
            .map(|r| {
                let label = presence_label(Some(r));
                let host = r.sink.host.as_str();
                if hwidth == 0 {
                    format!("  {:<width$}  {label:<pwidth$}", r.device)
                } else {
                    format!("  {:<width$}  {label:<pwidth$}  {host:<hwidth$}", r.device)
                }
            })
            .collect();
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    pub(crate) async fn dispatch_midi(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let access = match self.midi_access(caller) {
            Ok(access) => access,
            Err(e) => {
                return KjResult::Err(format!(
                    "kj midi: authorization unavailable: {e}. The loadout could not be read, so the verb is refused."
                ));
            }
        };
        if matches!(access, MidiAccess::Closed) {
            return self.midi_denial(caller, "midi", Capability::Listen);
        }
        if argv.is_empty() {
            return match access {
                MidiAccess::Full => clap_help_for::<MidiArgs>(),
                MidiAccess::Inventory => {
                    KjResult::ok_ephemeral(midi_inventory_help(), ContentType::Plain)
                }
                MidiAccess::Closed => unreachable!("closed callers returned above"),
            };
        }
        let parsed = match super::try_parse_cached::<MidiArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(access, MidiAccess::Inventory) {
                    let leaf = argv.first().map(String::as_str).unwrap_or("");
                    if matches!(leaf, "show" | "cat" | "send" | "identify" | "panic") {
                        let verb = format!("midi {leaf}");
                        return self.midi_denial(caller, &verb, Capability::House);
                    }
                }
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return match access {
                        MidiAccess::Full => KjResult::ok_ephemeral(e.to_string(), ContentType::Plain),
                        MidiAccess::Inventory => {
                            let leaf = argv.first().map(String::as_str).unwrap_or("");
                            if matches!(leaf, "list" | "ls") {
                                KjResult::ok_ephemeral(e.to_string(), ContentType::Plain)
                            } else {
                                KjResult::ok_ephemeral(midi_inventory_help(), ContentType::Plain)
                            }
                        }
                        MidiAccess::Closed => self.midi_denial(caller, "midi", Capability::Listen),
                    };
                }
                return KjResult::Err(format!("kj midi: {e}"));
            }
        };
        // Parsed gate: `listen` reaches only the presence-backed inventory and
        // never a VFS read, host-path check, sink exchange, or RenderCue.
        if matches!(access, MidiAccess::Inventory) {
            match &parsed.command {
                MidiCommand::List => return self.midi_listen_list().await,
                MidiCommand::Show { .. } => {
                    return self.midi_denial(caller, "midi show", Capability::House);
                }
                MidiCommand::Send { .. } => {
                    return self.midi_denial(caller, "midi send", Capability::House);
                }
                MidiCommand::Identify { .. } => {
                    return self.midi_denial(caller, "midi identify", Capability::House);
                }
                MidiCommand::Panic { .. } => {
                    return self.midi_denial(caller, "midi panic", Capability::House);
                }
            }
        }
        // `@<path>` reads a host file without the VFS; the kernel's own state
        // and grant files are refused (`vfs::config_writes::refuse_host_read`).
        if let MidiCommand::Send { message: SendMessage::Sysex { data }, .. } = &parsed.command
            && let Some(path) = data.strip_prefix('@')
            && let Err(e) = self.refuse_host_read(path).await
        {
            return KjResult::Err(format!("kj midi send sysex: {e}"));
        }
        match parsed.command {
            MidiCommand::List => self.midi_list().await,
            MidiCommand::Show { name, raw } => self.midi_show(&name, raw).await,
            MidiCommand::Send { device, message, context } => {
                self.midi_send(&device, &message, context.as_deref(), caller).await
            }
            MidiCommand::Identify { device, timeout_ms } => {
                self.midi_identify(&device, timeout_ms).await
            }
            MidiCommand::Panic { device, context } => {
                self.midi_panic(device.as_deref(), context.as_deref(), caller).await
            }
        }
    }

    async fn midi_device_must_exist(&self, verb: &str, name: &str) -> Result<String, String> {
        use crate::vfs::{VfsError, VfsOps};
        let canonical = midi_device_canonical(name).map_err(|e| format!("kj midi {verb}: {e}"))?;
        match self.kernel().vfs().read_all(std::path::Path::new(&canonical)).await {
            Ok(_) => Ok(canonical),
            Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => Err(format!(
                "kj midi {verb}: unknown device '{name}' (no profile at {canonical}) \
                 — `kj midi list` shows what this kernel knows"
            )),
            Err(e) => Err(format!("kj midi {verb}: '{canonical}': {e}")),
        }
    }

    /// Warn if `device` is absent or unknown; never gates emission.
    fn presence_warning(&self, device: &str) -> Option<String> {
        match self.kernel().midi_presence().get(device) {
            Some(r) if r.present => None,
            Some(_) => Some(format!(
                "'{device}' was last reported ABSENT — sending anyway; \
                 a sink that can't route it will drop the cue"
            )),
            None => Some(format!(
                "presence of '{device}' is UNKNOWN to this kernel (no sink has reported it) \
                 — sending anyway; a sink that can't route it will drop the cue"
            )),
        }
    }

    fn publish_control(
        &self,
        context_id: kaijutsu_types::ContextId,
        device: &str,
        events: Vec<MidiControlEvent>,
    ) -> usize {
        let envelope = MidiControl::new(device, events);
        let cue = RenderCue {
            mime: MIDI_CONTROL_MIME.to_string(),
            payload: CuePayload::Inline(envelope.to_bytes()),
            lead: std::time::Duration::ZERO,
            // Unstamped so sinks never drop a control/panic cue for staleness.
            epoch_ns: 0,
            onset_beat: None,
        };
        self.kernel()
            .block_flows()
            .publish(BlockFlow::RenderCue { context_id, cue })
    }

    async fn midi_send(
        &self,
        device: &str,
        message: &SendMessage,
        context: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        if let Err(e) = self.midi_device_must_exist("send", device).await {
            return KjResult::Err(e);
        }
        let events = match compose_send(message) {
            Ok(e) => e,
            Err(e) => return KjResult::Err(format!("kj midi send: {e}")),
        };
        let context_id = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg(context, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj midi send: {e}")),
            }
        };
        let warning = self.presence_warning(device);
        let count = events.len();
        let receivers = self.publish_control(context_id, device, events);
        let subject = describe_send(message);
        emit_result(device, &subject, count, receivers, warning.into_iter().collect())
    }

    async fn midi_panic(
        &self,
        device: Option<&str>,
        context: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let devices: Vec<String> = match device {
            Some(name) => {
                if let Err(e) = self.midi_device_must_exist("panic", name).await {
                    return KjResult::Err(e);
                }
                vec![name.to_string()]
            }
            None => {
                let live: Vec<String> = self
                    .kernel()
                    .midi_presence()
                    .snapshot()
                    .into_iter()
                    .filter(|r| r.present)
                    .map(|r| r.device)
                    .collect();
                if live.is_empty() {
                    return KjResult::Err(
                        "kj midi panic: no device is reported live on this rig — \
                         name one explicitly (`kj midi panic '<device>'`) to send anyway, \
                         or check `kj midi list`"
                            .to_string(),
                    );
                }
                live
            }
        };
        let context_id = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg(context, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj midi panic: {e}")),
            }
        };

        let mut warnings = Vec::new();
        let mut receivers = 0usize;
        let count = panic_messages().len();
        for name in &devices {
            warnings.extend(self.presence_warning(name));
            receivers = receivers.max(self.publish_control(context_id, name, panic_messages()));
        }
        emit_result(
            &devices.join(", "),
            "panic (all-notes-off + all-sound-off, all 16 channels)",
            count * devices.len(),
            receivers,
            warnings,
        )
    }

    /// Universal Identity Request (`F0 7E 7F 06 01 F7`) via the sink that reported `device` live.
    async fn midi_identify(&self, device: &str, timeout_ms: u32) -> KjResult {
        use crate::midi_identity::{IDENTITY_REPLY_PREFIX, IDENTITY_REQUEST, hex};

        let canonical = match self.midi_device_must_exist("identify", device).await {
            Ok(c) => c,
            Err(e) => return KjResult::Err(e),
        };
        let bare = canonical
            .rsplit('/')
            .next()
            .unwrap_or(&canonical)
            .to_string();

        // Presence gates here because an exchange must target one reporting sink connection.
        let record = match self.kernel().midi_presence().get(&bare) {
            Some(r) if r.present => r,
            Some(r) => {
                return KjResult::Err(format!(
                    "kj midi identify: '{bare}' was last reported ABSENT{} — an exchange \
                     needs a sink that can actually reach the device. Plug it in, or \
                     check `kj midi list`.",
                    if r.sink.host.is_empty() {
                        String::new()
                    } else {
                        format!(" by {}", r.sink.host)
                    }
                ));
            }
            None => {
                return KjResult::Err(format!(
                    "kj midi identify: presence of '{bare}' is UNKNOWN to this kernel \
                     (no sink has reported it) — that is not the same as absent: this \
                     kernel simply has not been told. Connect a sink (or check \
                     `kj midi list`) and try again."
                ));
            }
        };

        let reply = match self
            .kernel()
            .midi_exchange()
            .exchange(
                record.sink.connection,
                &bare,
                IDENTITY_REQUEST.to_vec(),
                IDENTITY_REPLY_PREFIX.to_vec(),
                timeout_ms,
            )
            .await
        {
            Ok(bytes) => bytes,
            Err(e) => {
                let where_ = if record.sink.host.is_empty() {
                    String::new()
                } else {
                    format!(" (sink on {})", record.sink.host)
                };
                return KjResult::Err(format!(
                    "kj midi identify: '{bare}'{where_}: {e}"
                ));
            }
        };

        let identity = match crate::midi_identity::parse_identity_reply(&reply) {
            Ok(id) => id,
            Err(e) => {
                return KjResult::Err(format!(
                    "kj midi identify: '{bare}' answered, but the reply is not a usable \
                     Identity Reply: {e} (raw: {})",
                    hex(&reply)
                ));
            }
        };

        let at_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        // If the sink disconnected mid-exchange, still report the parsed identity.
        let mut warnings: Vec<String> = Vec::new();
        if let Err(e) = self
            .kernel()
            .midi_presence()
            .record_identity(&bare, identity.clone(), at_ns)
        {
            warnings.push(format!(
                "the reply could not be filed at /run/midi/{bare}: {e}"
            ));
        }

        let data = serde_json::json!({
            "device": bare,
            "host": record.sink.host,
            "identity": identity.to_json(),
            "at": at_ns,
            "source": crate::midi_presence::SOURCE_PULLED,
            "warnings": warnings,
        });
        let mut message = format!("{bare}: {}\n", identity.summary());
        message.push_str(&format!("raw:      {}\n", hex(&identity.raw)));
        message.push_str(&format!("recorded: /run/midi/{bare} (source: pulled)\n"));
        for w in &warnings {
            message.push_str(&format!("warning:  {w}\n"));
        }
        KjResult::ok_typed_with_data(message, ContentType::Plain, data)
    }

    async fn midi_list(&self) -> KjResult {
        use crate::vfs::{VfsError, VfsOps};
        let vfs = self.kernel().vfs();
        let dir = devices_dir();
        let entries = match vfs.readdir(std::path::Path::new(&dir)).await {
            Ok(e) => e,
            Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => Vec::new(),
            Err(e) => return KjResult::Err(format!("kj midi list: readdir {dir}: {e}")),
        };

        let presence = self.kernel().midi_presence();
        let mut rows: Vec<(String, String, &'static str, Option<_>, &'static str)> = Vec::new();
        for entry in entries {
            use crate::vfs::FileType;
            let (title, kind) = match entry.kind {
                FileType::File => {
                    let path = midi_device_path(&entry.name);
                    let title = match vfs.read_all(std::path::Path::new(&path)).await {
                        Ok(bytes) => match String::from_utf8(bytes) {
                            Ok(s) => doc_title(&s),
                            Err(e) => {
                                return KjResult::Err(format!(
                                    "kj midi list: '{path}' is not valid UTF-8: {e}"
                                ));
                            }
                        },
                        Err(e) => return KjResult::Err(format!("kj midi list: read {path}: {e}")),
                    };
                    (title, "profile")
                }
                FileType::Directory => (BUCKET_PLACEHOLDER_TITLE.to_string(), "bucket"),
                FileType::Symlink => continue,
            };
            let record = presence.get(&entry.name);
            let label = presence_label(record.as_ref());
            rows.push((entry.name, title, label, record, kind));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));

        let data = serde_json::Value::Array(
            rows.iter()
                .map(|(name, title, label, record, kind)| {
                    serde_json::json!({
                        "name": name,
                        "title": title,
                        "presence": label,
                        "at": record.as_ref().map(|r| r.at_ns),
                        "backend": record.as_ref().map(|r| r.backend.clone()),
                        "host": record
                            .as_ref()
                            .map(|r| r.sink.host.clone())
                            .filter(|h| !h.is_empty()),
                        "kind": kind,
                    })
                })
                .collect(),
        );
        if rows.is_empty() {
            return KjResult::ok_with_data("(no device profiles)".to_string(), data);
        }
        let width = rows.iter().map(|(n, ..)| n.len()).max().unwrap_or(0);
        let pwidth = rows.iter().map(|(_, _, p, ..)| p.len()).max().unwrap_or(0);
        let host_of = |record: &Option<crate::midi_presence::MidiPresenceRecord>| -> String {
            record
                .as_ref()
                .map(|r| r.sink.host.clone())
                .filter(|h| !h.is_empty())
                .unwrap_or_default()
        };
        let hwidth = rows
            .iter()
            .map(|(_, _, _, record, _)| host_of(record).len())
            .max()
            .unwrap_or(0);
        let lines: Vec<String> = rows
            .iter()
            .map(|(name, title, label, record, _)| {
                if hwidth == 0 {
                    return format!("  {name:<width$}  {label:<pwidth$}  {title}");
                }
                let host = host_of(record);
                format!("  {name:<width$}  {label:<pwidth$}  {host:<hwidth$}  {title}")
            })
            .collect();
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    async fn midi_show(&self, name: &str, raw: bool) -> KjResult {
        use crate::vfs::{VfsError, VfsOps};
        let canonical = match midi_device_canonical(name) {
            Ok(c) => c,
            Err(e) => return KjResult::Err(format!("kj midi show: {e}")),
        };
        let vfs = self.kernel().vfs();
        let content = match vfs.read_all(std::path::Path::new(&canonical)).await {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) => {
                    return KjResult::Err(format!(
                        "kj midi show: '{canonical}' is not valid UTF-8: {e}"
                    ));
                }
            },
            Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => {
                return KjResult::Err(format!(
                    "kj midi show: unknown device '{name}' (no profile at {canonical})"
                ));
            }
            Err(e) => return KjResult::Err(format!("kj midi show: '{canonical}': {e}")),
        };

        if raw {
            return KjResult::ok(content);
        }

        let bare = canonical.rsplit('/').next().unwrap_or(&canonical);
        let presence = self.kernel().midi_presence().get(bare);
        let label = presence_label(presence.as_ref());
        let record = serde_json::json!({
            "path": canonical,
            "name": bare,
            "content_length": content.len(),
            "content": content,
            "presence": label,
            "presence_record": presence.as_ref().map(|r| r.to_json()),
        });
        let ports = presence
            .as_ref()
            .filter(|r| r.present)
            .map(|r| {
                r.ports
                    .iter()
                    .map(|p| format!("{} ({})", p.name, p.address))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .map(|s| format!("ports:   {s}\n"))
            .unwrap_or_default();
        let host = presence
            .as_ref()
            .map(|r| r.sink.host.clone())
            .filter(|h| !h.is_empty())
            .map(|h| format!("host:    {h}\n"))
            .unwrap_or_default();
        let out = format!(
            "path:    {canonical}\nlength:  {} bytes\npresent: {label}\n{host}{ports}\n{content}\n",
            content.len(),
        );
        KjResult::ok_typed_with_data(out, ContentType::Markdown, record)
    }
}

// Verb class: kj/effect.rs
impl Classify for MidiArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for MidiCommand {
    fn effect(&self) -> Effect {
        match self {
            MidiCommand::List | MidiCommand::Show { .. } => Effect::Read,
            MidiCommand::Send { message, .. } => message.effect(),
            MidiCommand::Identify { .. } | MidiCommand::Panic { .. } => Effect::Write,
        }
    }
}

impl Classify for SendMessage {
    fn effect(&self) -> Effect {
        match self {
            SendMessage::Note { .. }
            | SendMessage::Cc { .. }
            | SendMessage::Pc { .. }
            | SendMessage::Sysex { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::KjResult;
    use crate::kj::test_helpers::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn canonical_accepts_bare_and_full_rejects_nesting() {
        assert_eq!(
            midi_device_canonical("minibrute").unwrap(),
            "/config/midi/devices/minibrute"
        );
        assert_eq!(
            midi_device_canonical("/config/midi/devices/timidity").unwrap(),
            "/config/midi/devices/timidity"
        );
        assert!(midi_device_canonical("sub/device").is_err());
        assert!(midi_device_canonical("/config/midi/devices/a/b").is_err());
        assert!(midi_device_canonical("").is_err());
        assert!(midi_device_canonical("..").is_err());
    }

    #[test]
    fn doc_title_strips_heading_and_falls_back() {
        assert_eq!(
            doc_title("# Arturia MiniBrute (original) — device profile\n\nbody"),
            "Arturia MiniBrute (original) — device profile"
        );
        assert_eq!(doc_title("\n\n   \n"), "(untitled)");
        assert_eq!(doc_title("plain first line\nmore"), "plain first line");
    }

    #[tokio::test]
    async fn fresh_kernel_seeds_midi_devices_into_the_vfs() {
        let d = test_dispatcher_rc().await;
        use crate::vfs::VfsOps;
        let names: Vec<_> = d
            .kernel()
            .vfs()
            .readdir(std::path::Path::new("/config/midi/devices"))
            .await
            .expect("readdir /config/midi/devices")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"minibrute".to_string()), "names: {names:?}");
        assert!(names.contains(&"timidity".to_string()), "names: {names:?}");
        assert!(names.contains(&"keystep-pro".to_string()), "names: {names:?}");
        assert!(
            names.contains(&"keylab-88-mkii".to_string()),
            "names: {names:?}"
        );
    }

    #[tokio::test]
    async fn list_shows_all_four_shipped_devices_with_titles() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("array");
                let title_contains = |name: &str, needle: &str| {
                    let row = arr
                        .iter()
                        .find(|row| row["name"] == name)
                        .unwrap_or_else(|| panic!("{name} row present"));
                    assert!(
                        row["title"].as_str().is_some_and(|t| t.contains(needle)),
                        "{name} title: {row:?}"
                    );
                    assert_eq!(row["kind"], "profile", "{name} kind: {row:?}");
                };
                title_contains("minibrute", "MiniBrute");
                title_contains("timidity", "TiMidity");
                title_contains("keystep-pro", "KeyStep Pro");
                title_contains("keylab-88-mkii", "KeyLab mkII 88");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_non_json_renders_a_labelled_line_per_device() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("minibrute"), "message: {message}");
                assert!(message.contains("timidity"), "message: {message}");
                assert!(message.contains("keystep-pro"), "message: {message}");
                assert!(message.contains("keylab-88-mkii"), "message: {message}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn show_returns_the_seeded_document_content() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("midi"), s("show"), s("minibrute")], &c)
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["path"].as_str(), Some("/config/midi/devices/minibrute"));
                let content = v["content"].as_str().expect("content present");
                assert!(content.contains("MiniBrute"), "content: {content}");
                assert!(content.contains("\"device\": \"minibrute\""), "content: {content}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn show_raw_emits_exactly_the_stored_document() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("midi"), s("show"), s("timidity"), s("--raw")], &c)
            .await;
        match result {
            KjResult::Ok { message, .. } => {
                assert!(message.starts_with("# TiMidity"), "message: {message}");
                // No decoration header leaked into the raw body.
                assert!(!message.starts_with("path:"), "message: {message}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn show_unknown_device_errors_loudly() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("midi"), s("show"), s("nonesuch")], &c)
            .await;
        match result {
            KjResult::Err(msg) => {
                assert!(msg.contains("unknown device"), "msg: {msg}");
                assert!(msg.contains("nonesuch"), "msg: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn show_rejects_nested_or_escaping_names() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("midi"), s("show"), s("../../etc/passwd")], &c)
            .await;
        match result {
            KjResult::Err(msg) => assert!(msg.contains("flat namespace"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_renders_a_placeholder_row_for_a_bucket_directory() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new("/config/midi/devices/future-bucket/S00-notes.md"),
                b"stub rc-style bucket file, not a seed",
            )
            .await
            .expect("write nested bucket file");

        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("array");
                let bucket = arr
                    .iter()
                    .find(|row| row["name"] == "future-bucket")
                    .expect("future-bucket row present");
                assert_eq!(bucket["kind"], "bucket", "row: {bucket:?}");
                assert_eq!(
                    bucket["title"],
                    BUCKET_PLACEHOLDER_TITLE,
                    "row: {bucket:?}"
                );
                // The real profiles are still there alongside it.
                assert!(
                    arr.iter().any(|row| row["name"] == "minibrute"),
                    "arr: {arr:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_non_json_renders_the_bucket_placeholder_too() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new("/config/midi/devices/future-bucket/S00-notes.md"),
                b"stub rc-style bucket file, not a seed",
            )
            .await
            .expect("write nested bucket file");

        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { message, .. } => {
                let line = message
                    .lines()
                    .find(|l| l.contains("future-bucket"))
                    .expect("future-bucket row");
                assert!(
                    line.contains("bucket device — kj midi bucket support not built yet"),
                    "line: {line}"
                );
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    // Presence tests

    use crate::midi_presence::{MidiPortFact, MidiPresenceRecord, SinkAttribution};

    fn sink_report(device: &str, present: bool, at_ns: u64) -> MidiPresenceRecord {
        sink_report_from(device, present, at_ns, "harbor")
    }

    fn sink_report_from(
        device: &str,
        present: bool,
        at_ns: u64,
        host: &str,
    ) -> MidiPresenceRecord {
        MidiPresenceRecord::from_sink(
            device,
            present,
            "alsa",
            if present {
                vec![MidiPortFact {
                    name: "MiniBrute MIDI 1".into(),
                    address: "24:0".into(),
                }]
            } else {
                vec![]
            },
            at_ns,
            SinkAttribution::new(kaijutsu_types::SessionId::new(), host),
        )
    }

    #[tokio::test]
    async fn list_presence_is_unknown_until_a_sink_reports() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                for row in v.as_array().expect("array") {
                    assert_eq!(row["presence"], "unknown", "row: {row}");
                    assert!(row["at"].is_null(), "row: {row}");
                }
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_presence_follows_sink_reports_through_plug_and_unplug() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let presence = d.kernel().midi_presence().clone();

        presence.record(sink_report("minibrute", true, 1_000)).unwrap();
        let row = |v: &serde_json::Value, name: &str| -> serde_json::Value {
            v.as_array()
                .expect("array")
                .iter()
                .find(|r| r["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("row {name} present"))
        };

        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        let KjResult::Ok { data: Some(v), .. } = result else {
            panic!("expected Ok with data");
        };
        assert_eq!(row(&v, "minibrute")["presence"], "live");
        assert_eq!(row(&v, "minibrute")["at"], 1_000);
        assert_eq!(row(&v, "minibrute")["backend"], "alsa");
        assert_eq!(row(&v, "timidity")["presence"], "unknown");

        presence.record(sink_report("minibrute", false, 2_000)).unwrap();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        let KjResult::Ok { data: Some(v), .. } = result else {
            panic!("expected Ok with data");
        };
        assert_eq!(row(&v, "minibrute")["presence"], "absent");
        assert_eq!(row(&v, "minibrute")["at"], 2_000);
    }

    #[tokio::test]
    async fn list_non_json_renders_the_presence_column() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report("minibrute", true, 1))
            .unwrap();

        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { message, .. } => {
                let line = message
                    .lines()
                    .find(|l| l.contains("minibrute"))
                    .expect("minibrute row");
                assert!(line.contains("live"), "line: {line}");
                let other = message
                    .lines()
                    .find(|l| l.contains("timidity"))
                    .expect("timidity row");
                assert!(other.contains("unknown"), "line: {other}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_says_which_host_a_device_is_live_on() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report_from("minibrute", true, 1, "harbor"))
            .unwrap();

        let KjResult::Ok { data: Some(v), .. } =
            d.dispatch(&[s("midi"), s("list")], &c).await
        else {
            panic!("expected Ok with data");
        };
        let row = |name: &str| -> serde_json::Value {
            v.as_array()
                .expect("array")
                .iter()
                .find(|r| r["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("row {name} present"))
        };
        assert_eq!(row("minibrute")["host"], "harbor");
        assert!(row("timidity")["host"].is_null());
    }

    #[tokio::test]
    async fn list_non_json_renders_the_host_column() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report_from("minibrute", true, 1, "harbor"))
            .unwrap();

        let KjResult::Ok { message, .. } = d.dispatch(&[s("midi"), s("list")], &c).await else {
            panic!("expected Ok");
        };
        let line = message
            .lines()
            .find(|l| l.contains("minibrute"))
            .expect("minibrute row");
        assert!(line.contains("live"), "line: {line}");
        assert!(line.contains("harbor"), "line: {line}");
    }

    #[tokio::test]
    async fn list_non_json_omits_the_host_column_when_nobody_reported() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let KjResult::Ok { message, .. } = d.dispatch(&[s("midi"), s("list")], &c).await else {
            panic!("expected Ok");
        };
        let line = message
            .lines()
            .find(|l| l.contains("minibrute"))
            .expect("minibrute row");
        let after = line.split("unknown").nth(1).expect("presence label");
        assert!(
            after.starts_with("  ") && !after.starts_with("   "),
            "the title must follow the label directly, with no blank \
             where-column between them: {line:?}"
        );
    }

    #[tokio::test]
    async fn show_includes_the_presence_record() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report("minibrute", true, 7))
            .unwrap();

        let result = d
            .dispatch(&[s("midi"), s("show"), s("minibrute")], &c)
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["presence"], "live");
                assert_eq!(v["presence_record"]["present"]["value"], true);
                assert_eq!(v["presence_record"]["present"]["source"], "sink");
                assert_eq!(v["presence_record"]["ports"]["value"][0]["address"], "24:0");
                assert_eq!(v["presence_record"]["host"]["value"], "harbor");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn show_non_json_names_the_reporting_host() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report_from("minibrute", true, 7, "ember"))
            .unwrap();

        let KjResult::Ok { message, .. } = d
            .dispatch(&[s("midi"), s("show"), s("minibrute")], &c)
            .await
        else {
            panic!("expected Ok");
        };
        assert!(message.contains("host:    ember"), "message: {message}");
    }

    #[tokio::test]
    async fn a_reaped_connection_takes_its_rows_and_run_files_with_it() {
        use crate::vfs::{VfsError, VfsOps};
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let record = sink_report_from("minibrute", true, 1, "harbor");
        let connection = record.sink.connection;
        d.kernel().midi_presence().record(record).unwrap();

        d.kernel().midi_presence().reap_connection(connection);

        let KjResult::Ok { data: Some(v), .. } =
            d.dispatch(&[s("midi"), s("list")], &c).await
        else {
            panic!("expected Ok with data");
        };
        let row = v
            .as_array()
            .expect("array")
            .iter()
            .find(|r| r["name"] == "minibrute")
            .cloned()
            .expect("row minibrute present");
        assert_eq!(row["presence"], "unknown", "reaped reads as unknown");
        assert!(row["host"].is_null());
        assert!(row["at"].is_null());

        assert!(
            matches!(
                d.kernel()
                    .vfs()
                    .read_all(std::path::Path::new("/run/midi/minibrute"))
                    .await,
                Err(VfsError::NotFound(_))
            ),
            "the /run entry must be gone, not a lingering present=true file"
        );
    }

    #[tokio::test]
    async fn the_run_midi_view_agrees_with_the_list_column() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        d.kernel()
            .midi_presence()
            .record(sink_report("minibrute", true, 5))
            .unwrap();

        let names: Vec<String> = d
            .kernel()
            .vfs()
            .readdir(std::path::Path::new("/run/midi"))
            .await
            .expect("readdir /run/midi")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["minibrute".to_string()]);

        let bytes = d
            .kernel()
            .vfs()
            .read_all(std::path::Path::new("/run/midi/minibrute"))
            .await
            .expect("read /run/midi/minibrute");
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["present"]["value"], true);
        assert_eq!(doc["present"]["source"], "sink");
        assert_eq!(doc["present"]["at"], 5);
    }

    // Emit tests (send / panic)

    use kaijutsu_audio::{CuePayload, MIDI_CONTROL_MIME, MidiControl};

    /// Subscribe before dispatching (`FlowBus` is a live broadcast, not a queue).
    fn cue_sub(d: &crate::kj::KjDispatcher) -> crate::flows::Subscription<crate::flows::BlockFlow> {
        d.kernel().block_flows().subscribe("block.render_cue")
    }

    fn expect_control_cue(sub: &mut crate::flows::Subscription<crate::flows::BlockFlow>) -> (MidiControl, RenderCue) {
        let msg = sub.try_recv().expect("a RenderCue should have been published");
        match msg.payload {
            crate::flows::BlockFlow::RenderCue { cue, .. } => {
                assert_eq!(cue.mime, MIDI_CONTROL_MIME, "control cues get their own mime");
                assert_eq!(
                    cue.lead,
                    std::time::Duration::ZERO,
                    "a control send is onset-now (lead 0)"
                );
                let CuePayload::Inline(bytes) = &cue.payload else {
                    panic!("control cues are always inline, never CAS: {:?}", cue.payload);
                };
                let envelope = MidiControl::parse(std::str::from_utf8(bytes).expect("utf8"))
                    .expect("the published envelope must parse");
                (envelope, cue)
            }
            other => panic!("expected RenderCue, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_note_publishes_a_device_addressed_control_cue() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);

        let result = d
            .dispatch(
                &[
                    s("midi"), s("send"), s("minibrute"), s("note"),
                    s("1"), s("60"), s("100"), s("--off-ms"), s("250"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "send failed: {result:?}");

        let (envelope, _cue) = expect_control_cue(&mut sub);
        assert_eq!(envelope.device, "minibrute", "the cue names the DEVICE, not a port");
        assert_eq!(
            envelope.decoded().unwrap(),
            vec![(0, vec![0x90, 60, 100]), (250, vec![0x80, 60, 0])],
        );
    }

    #[tokio::test]
    async fn send_uses_front_panel_channel_numbering_on_the_wire() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("16"), s("74"), s("64")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.decoded().unwrap(), vec![(0, vec![0xBF, 74, 64])]);
    }

    #[tokio::test]
    async fn send_pc_is_a_two_byte_program_change() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(&[s("midi"), s("send"), s("timidity"), s("pc"), s("2"), s("40")], &c)
            .await;
        assert!(result.is_ok(), "send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.device, "timidity");
        assert_eq!(envelope.decoded().unwrap(), vec![(0, vec![0xC1, 40])]);
    }

    #[tokio::test]
    async fn an_ungated_note_sends_exactly_one_message() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("note"), s("1"), s("60"), s("100")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.decoded().unwrap(), vec![(0, vec![0x90, 60, 100])]);
    }

    #[tokio::test]
    async fn send_to_an_unknown_device_errors_and_publishes_nothing() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("nonesuch"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match result {
            KjResult::Err(msg) => {
                assert!(msg.contains("unknown device"), "msg: {msg}");
                assert!(msg.contains("nonesuch"), "msg: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(sub.try_recv().is_none(), "an unknown device must publish no cue");
    }

    #[tokio::test]
    async fn send_to_an_unreported_device_warns_but_still_sends() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match &result {
            KjResult::Ok { message, data: Some(v), .. } => {
                assert!(message.contains("warning"), "message: {message}");
                let warnings = v["warnings"].as_array().expect("warnings array");
                assert!(
                    warnings.iter().any(|w| w.as_str().is_some_and(|w| w.contains("UNKNOWN"))),
                    "warnings: {warnings:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.device, "minibrute", "the cue went out regardless");
    }

    #[tokio::test]
    async fn send_to_a_live_device_carries_no_presence_warning() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report("minibrute", true, 1))
            .unwrap();
        let _sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let warnings = v["warnings"].as_array().expect("warnings array");
                assert!(
                    !warnings.iter().any(|w| w.as_str().is_some_and(|w| w.contains("UNKNOWN")
                        || w.contains("ABSENT"))),
                    "a live device needs no presence warning: {warnings:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_to_an_absent_device_says_absent_not_unknown() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report("minibrute", false, 1))
            .unwrap();
        let _sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let warnings = v["warnings"].as_array().expect("warnings array");
                assert!(
                    warnings.iter().any(|w| w.as_str().is_some_and(|w| w.contains("ABSENT"))),
                    "warnings: {warnings:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_send_result_is_visible_to_the_model_not_ephemeral() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { ephemeral, .. } => {
                assert!(!ephemeral, "a device context's tool result must reach the model")
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_send_with_no_attached_sink_warns_about_zero_listeners() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["receivers"], 0);
                let warnings = v["warnings"].as_array().expect("warnings array");
                assert!(
                    warnings.iter().any(|w| w.as_str().is_some_and(|w| w.contains("0 listeners"))),
                    "warnings: {warnings:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn panic_sends_all_notes_off_then_all_sound_off_on_every_channel() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d.dispatch(&[s("midi"), s("panic"), s("minibrute")], &c).await;
        assert!(result.is_ok(), "panic failed: {result:?}");

        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.device, "minibrute");
        let messages = envelope.decoded().unwrap();
        assert_eq!(messages.len(), 32, "16 channels x 2 controllers");
        for ch in 0..16u8 {
            assert_eq!(messages[ch as usize * 2], (0, vec![0xB0 | ch, 123, 0]));
            assert_eq!(messages[ch as usize * 2 + 1], (0, vec![0xB0 | ch, 120, 0]));
        }
    }

    #[tokio::test]
    async fn panic_with_no_device_fans_out_to_every_live_device() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let presence = d.kernel().midi_presence();
        presence.record(sink_report("minibrute", true, 1)).unwrap();
        presence.record(sink_report("keystep-pro", true, 1)).unwrap();
        presence.record(sink_report("timidity", false, 1)).unwrap();
        let mut sub = cue_sub(&d);

        let result = d.dispatch(&[s("midi"), s("panic")], &c).await;
        assert!(result.is_ok(), "panic failed: {result:?}");

        let mut devices = vec![expect_control_cue(&mut sub).0.device, expect_control_cue(&mut sub).0.device];
        devices.sort();
        assert_eq!(devices, vec!["keystep-pro".to_string(), "minibrute".to_string()]);
        assert!(sub.try_recv().is_none(), "exactly one cue per live device");
    }

    #[tokio::test]
    async fn panic_with_nothing_live_is_a_loud_error() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        match d.dispatch(&[s("midi"), s("panic")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("no device is reported live"), "msg: {msg}");
                assert!(msg.contains("kj midi panic '<device>'"), "names the escape hatch: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(sub.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_named_panic_works_on_an_unreported_device() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d.dispatch(&[s("midi"), s("panic"), s("timidity")], &c).await;
        assert!(result.is_ok(), "panic failed: {result:?}");
        assert_eq!(expect_control_cue(&mut sub).0.device, "timidity");
    }

    #[tokio::test]
    async fn panic_on_an_unknown_device_errors_and_publishes_nothing() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        match d.dispatch(&[s("midi"), s("panic"), s("nonesuch")], &c).await {
            KjResult::Err(msg) => assert!(msg.contains("unknown device"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(sub.try_recv().is_none());
    }

    #[test]
    fn the_context_flag_is_accepted_after_the_message_verb() {
        // `no_binary_name` — the dispatcher hands the noun's ARGV, not "midi".
        let args =
            MidiArgs::try_parse_from(["send", "minibrute", "cc", "1", "74", "64", "-c", "scratch"])
                .expect("parse");
        match args.command {
            MidiCommand::Send { device, context, message } => {
                assert_eq!(device, "minibrute");
                assert_eq!(context.as_deref(), Some("scratch"));
                assert!(matches!(message, SendMessage::Cc { channel: 1, controller: 74, value: 64 }));
            }
            other => panic!("expected Send, got {other:?}"),
        }
    }

    // Range validation (pure)

    #[test]
    fn channel_numbering_refuses_zero_and_seventeen() {
        assert_eq!(wire_channel(1), Ok(0));
        assert_eq!(wire_channel(16), Ok(15));
        assert!(wire_channel(0).is_err());
        assert!(wire_channel(17).is_err());
    }

    #[test]
    fn a_data_byte_above_seven_bits_is_refused_by_name() {
        assert_eq!(data_byte("velocity", 127), Ok(127));
        let err = data_byte("velocity", 200).unwrap_err();
        assert!(err.contains("velocity"), "err: {err}");
        assert!(err.contains("0-127"), "err: {err}");
    }

    #[tokio::test]
    async fn an_out_of_range_value_is_refused_before_anything_is_published() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        match d
            .dispatch(
                &[s("midi"), s("send"), s("minibrute"), s("note"), s("0"), s("60"), s("100")],
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("channel 0 out of range"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(sub.try_recv().is_none(), "a rejected message publishes nothing");
    }

    // SysEx (pure + wired)

    #[test]
    fn sysex_splits_a_stream_into_complete_messages() {
        let stream = [0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7, 0xF0, 0x00, 0x20, 0x6B, 0xF7];
        assert_eq!(
            split_sysex(&stream).unwrap(),
            vec![
                vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7],
                vec![0xF0, 0x00, 0x20, 0x6B, 0xF7],
            ]
        );
    }

    #[test]
    fn malformed_sysex_is_refused_by_name() {
        assert!(split_sysex(&[]).unwrap_err().contains("empty"));
        assert!(split_sysex(&[0xF0, 0x7E]).unwrap_err().contains("never reached F7"));
        assert!(split_sysex(&[0x7E, 0xF7]).unwrap_err().contains("must start with F0"));
        assert!(split_sysex(&[0xF0, 0xF0, 0xF7]).unwrap_err().contains("second F0"));
        assert!(split_sysex(&[0xF0, 0x90, 0xF7]).unwrap_err().contains("7-bit"));
    }

    #[test]
    fn sysex_hex_tolerates_the_separators_manuals_use() {
        let want = vec![vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7]];
        assert_eq!(sysex_messages("F0 7E 7F 06 01 F7").unwrap(), want);
        assert_eq!(sysex_messages("0xF0,0x7E,0x7F,0x06,0x01,0xF7").unwrap(), want);
        assert_eq!(sysex_messages("f07e7f0601f7").unwrap(), want);
    }

    #[tokio::test]
    async fn send_sysex_publishes_the_bytes_verbatim() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[s("midi"), s("send"), s("keystep-pro"), s("sysex"), s("F0 7E 7F 06 01 F7")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "sysex send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(
            envelope.decoded().unwrap(),
            vec![(0, vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7])]
        );
    }

    #[tokio::test]
    async fn send_sysex_reads_a_raw_syx_file() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("identity.syx");
        std::fs::write(&path, [0xF0u8, 0x7E, 0x7F, 0x06, 0x01, 0xF7]).expect("write syx");
        let mut sub = cue_sub(&d);
        let result = d
            .dispatch(
                &[
                    s("midi"), s("send"), s("keystep-pro"), s("sysex"),
                    format!("@{}", path.display()),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "sysex file send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(
            envelope.decoded().unwrap(),
            vec![(0, vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7])]
        );
    }

    #[tokio::test]
    async fn a_missing_sysex_file_is_a_loud_error() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        match d
            .dispatch(
                &[s("midi"), s("send"), s("keystep-pro"), s("sysex"), s("@/nope/missing.syx")],
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("sysex file"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_with_no_midi_mount_is_an_empty_listing_not_an_error() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("midi"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v.as_array().map(|a| a.len()), Some(0));
            }
            other => panic!("expected Ok with an empty array, got {other:?}"),
        }
    }

    // Identify / exchange tests

    use crate::midi_exchange::ExchangeRequest;

    fn identity_reply() -> Vec<u8> {
        vec![
            0xF0, 0x7E, 0x00, 0x06, 0x02, 0x00, 0x20, 0x6B, 0x01, 0x00, 0x02, 0x00, 0x01, 0x00,
            0x03, 0x04, 0xF7,
        ]
    }

    type FakeSinkCapture = (String, Vec<u8>, Vec<u8>, u32);

    fn spawn_fake_sink(
        d: &KjDispatcher,
        connection: kaijutsu_types::SessionId,
        answer: Result<Vec<u8>, String>,
    ) -> tokio::task::JoinHandle<Option<FakeSinkCapture>> {
        let mut rx = d.kernel().midi_exchange().register(connection).receiver;
        tokio::spawn(async move {
            let ExchangeRequest {
                port_or_device,
                payload,
                reply_match,
                timeout_ms,
                reply,
            } = rx.recv().await?;
            let _ = reply.send(answer);
            Some((port_or_device, payload, reply_match, timeout_ms))
        })
    }

    #[tokio::test]
    async fn identify_asks_the_sink_that_reported_the_device_and_files_the_answer() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        d.kernel().midi_presence().record(report).unwrap();
        let sink = spawn_fake_sink(&d, connection, Ok(identity_reply()));

        let result = d
            .dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c)
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["device"], "keystep-pro");
                assert_eq!(v["identity"]["manufacturerName"], "Arturia");
                assert_eq!(v["identity"]["family"], 1);
                assert_eq!(v["identity"]["model"], 2);
                assert_eq!(v["source"], "pulled");
                assert_eq!(
                    v["warnings"].as_array().map(|a| a.len()),
                    Some(0),
                    "a clean identify warns about nothing: {v}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }

        let (device, payload, reply_match, timeout_ms) =
            sink.await.unwrap().expect("the sink saw the exchange");
        assert_eq!(device, "keystep-pro");
        assert_eq!(payload, crate::midi_identity::IDENTITY_REQUEST.to_vec());
        assert_eq!(reply_match, vec![0xF0, 0x7E]);
        assert_eq!(timeout_ms, DEFAULT_EXCHANGE_TIMEOUT_MS);

        let json = d
            .kernel()
            .midi_presence()
            .get("keystep-pro")
            .expect("record")
            .to_json();
        assert_eq!(json["identity"]["source"], "pulled");
        assert_eq!(json["identity"]["value"]["manufacturer"], "00206b");
        assert_eq!(json["present"]["source"], "sink", "sink facts keep their own provenance");
    }

    #[tokio::test]
    async fn identify_passes_the_requested_timeout_to_the_sink() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        d.kernel().midi_presence().record(report).unwrap();
        let sink = spawn_fake_sink(&d, connection, Ok(identity_reply()));

        let result = d
            .dispatch(
                &[s("midi"), s("identify"), s("keystep-pro"), s("--timeout-ms"), s("250")],
                &c,
            )
            .await;
        assert!(matches!(result, KjResult::Ok { .. }), "result: {result:?}");
        assert_eq!(sink.await.unwrap().expect("asked").3, 250);
    }

    #[tokio::test]
    async fn identify_names_unknown_and_absent_as_different_states() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();

        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("UNKNOWN"), "msg: {msg}");
                assert!(msg.contains("not the same as absent"), "msg: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }

        d.kernel()
            .midi_presence()
            .record(sink_report("keystep-pro", false, 200))
            .unwrap();
        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("ABSENT"), "msg: {msg}");
                assert!(msg.contains("harbor"), "the error names WHERE it was seen: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn identify_refuses_a_device_with_no_profile() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        match d.dispatch(&[s("midi"), s("identify"), s("nonesuch")], &c).await {
            KjResult::Err(msg) => assert!(msg.contains("unknown device"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn identify_refuses_loudly_when_the_reporting_sink_serves_no_exchanges() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel()
            .midi_presence()
            .record(sink_report("keystep-pro", true, 100))
            .unwrap();
        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("serving exchanges"), "msg: {msg}");
                assert!(msg.contains("keystep-pro"), "msg: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn identify_surfaces_the_sinks_refusal_verbatim() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        d.kernel().midi_presence().record(report).unwrap();
        let _sink = spawn_fake_sink(
            &d,
            connection,
            Err("no reply within 2000ms (device silent)".into()),
        );
        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("no reply within 2000ms"), "msg: {msg}");
                assert!(msg.contains("harbor"), "and names which sink asked: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(
            d.kernel().midi_presence().get("keystep-pro").unwrap().identity.is_none(),
            "a refused exchange must file nothing"
        );
    }

    #[tokio::test]
    async fn identify_refuses_an_unparseable_reply_and_shows_the_bytes() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        d.kernel().midi_presence().record(report).unwrap();
        let _sink = spawn_fake_sink(&d, connection, Ok(vec![0xF0, 0x7E, 0x00, 0xF7]));
        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("not a usable"), "msg: {msg}");
                assert!(msg.contains("raw: f07e00f7"), "the evidence rides along: {msg}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        assert!(d.kernel().midi_presence().get("keystep-pro").unwrap().identity.is_none());
    }

    #[tokio::test]
    async fn identify_renders_a_human_line_naming_the_maker_and_the_record() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        d.kernel().midi_presence().record(report).unwrap();
        let _sink = spawn_fake_sink(&d, connection, Ok(identity_reply()));
        match d.dispatch(&[s("midi"), s("identify"), s("keystep-pro")], &c).await {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("Arturia (00206b)"), "message: {message}");
                assert!(message.contains("/run/midi/keystep-pro"), "message: {message}");
                assert!(message.contains("f07e00060200206b"), "message: {message}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    // Music grants: a Listen-only caller gets passive inventory only.

    fn bound_caller(
        d: &crate::kj::KjDispatcher,
        label: &str,
        grants: &[crate::mcp::Capability],
    ) -> crate::kj::KjCaller {
        let ctx = register_context(d, Some(label), None, kaijutsu_types::PrincipalId::new());
        let mut binding = crate::mcp::ContextToolBinding::new();
        for grant in grants {
            binding.grant(grant.clone());
        }
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        performer_caller(d, ctx)
    }

    #[tokio::test]
    async fn a_listen_grant_opens_only_passive_midi_inventory() {
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-listener-inventory", &[crate::mcp::Capability::Listen]);
        let presence = d.kernel().midi_presence();
        presence.record(sink_report("minibrute", true, 10)).unwrap();
        presence.record(sink_report("keystep-pro", false, 20)).unwrap();
        let mut sub = cue_sub(&d);

        for argv in [vec![s("list")], vec![s("ls")]] {
            let result = d.dispatch_midi(&argv, &c).await;
            let msg = result.message();
            assert!(result.is_ok(), "{argv:?} should be allowed for listen: {msg}");
            assert!(msg.contains("minibrute"), "{argv:?}: {msg}");
            assert!(msg.contains("keystep-pro"), "{argv:?}: {msg}");
            assert!(sub.try_recv().is_none(), "{argv:?} must publish no cue");
        }

        assert!(presence.get("minibrute").unwrap().identity.is_none());
        assert!(presence.get("keystep-pro").unwrap().identity.is_none());
    }

    #[tokio::test]
    async fn a_listen_grant_lists_runtime_presence_without_reading_profiles() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-listener-list-safe", &[crate::mcp::Capability::Listen]);
        let presence = d.kernel().midi_presence();
        presence.record(sink_report("minibrute", true, 10)).unwrap();
        presence.record(sink_report("timidity", false, 20)).unwrap();

        // A sibling secret, symlinks (file and profile-root directory), and a
        // non-UTF-8 profile would all fail or leak if list read the VFS.
        let vfs = d.kernel().vfs();
        vfs.write_all(std::path::Path::new("/config/midi/secret"), b"OUTSIDE PROFILE ROOT")
            .await
            .expect("write sibling file");
        vfs.write_all(
            std::path::Path::new("/config/midi/outside/pwned"),
            b"OUTSIDE PROFILE ROOT",
        )
        .await
        .expect("write outside profile dir");
        vfs.write_all(
            std::path::Path::new("/config/midi/devices/bad-utf8"),
            &[0xff, 0xfe],
        )
        .await
        .expect("write non-utf8 profile");
        vfs.symlink(
            std::path::Path::new("/config/midi/devices/escape"),
            std::path::Path::new("../secret"),
        )
        .await
        .expect("symlink outside profile root");
        vfs.rename(
            std::path::Path::new("/config/midi/devices"),
            std::path::Path::new("/config/midi/devices-real"),
        )
        .await
        .expect("move profile root");
        vfs.symlink(
            std::path::Path::new("/config/midi/devices"),
            std::path::Path::new("outside"),
        )
        .await
        .expect("symlink profile root");

        let mut sub = cue_sub(&d);
        let result = d.dispatch_midi(&[s("list")], &c).await;
        assert!(result.is_ok(), "listener list must not touch the VFS: {result:?}");
        let msg = result.message();
        assert!(msg.contains("minibrute") && msg.contains("timidity"), "presence names: {msg}");
        for forbidden in ["OUTSIDE PROFILE ROOT", "MiniBrute", "pwned", "escape", "bad-utf8"] {
            assert!(!msg.contains(forbidden), "listener list leaked {forbidden}: {msg}");
        }
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("array");
                let names: Vec<&str> = arr.iter().filter_map(|row| row["name"].as_str()).collect();
                assert_eq!(names, vec!["minibrute", "timidity"]);
                assert!(
                    arr.iter().all(|row| row.get("title").is_none()),
                    "listener list must not invent titles: {arr:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
        assert!(sub.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_listen_grant_refuses_every_emitting_route_without_side_effects() {
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-listener-emit", &[crate::mcp::Capability::Listen]);
        let presence = d.kernel().midi_presence();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        presence.record(report).unwrap();
        presence.record(sink_report("minibrute", true, 100)).unwrap();
        let mut rx = d.kernel().midi_exchange().register(connection).receiver;
        let before = presence.snapshot();
        let mut sub = cue_sub(&d);

        let routes = vec![
            vec![s("send"), s("minibrute"), s("note"), s("1"), s("60"), s("100")],
            vec![s("send"), s("minibrute"), s("note"), s("1"), s("60"), s("100"), s("--off-ms"), s("250")],
            vec![s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")],
            vec![s("send"), s("minibrute"), s("pc"), s("1"), s("5")],
            vec![s("send"), s("keystep-pro"), s("sysex"), s("F0 7E 7F 06 01 F7")],
            vec![s("send"), s("keystep-pro"), s("sysex"), s("@/nope/missing.syx")],
            vec![s("send"), s("minibrute"), s("note"), s("1"), s("60"), s("100"), s("-c"), s("other")],
            vec![s("identify"), s("keystep-pro"), s("--timeout-ms"), s("1")],
            vec![s("panic"), s("minibrute")],
            vec![s("panic")],
        ];
        for argv in &routes {
            let result = d.dispatch_midi(argv, &c).await;
            let msg = result.message();
            assert!(!result.is_ok(), "{argv:?} must be refused for listen: {msg}");
            assert!(msg.contains("denied"), "{argv:?}: {msg}");
            assert!(msg.contains("'house'"), "{argv:?} should name the gate: {msg}");
            assert!(!msg.contains("sysex file"), "{argv:?} was gated before host read: {msg}");
            assert!(sub.try_recv().is_none(), "{argv:?} published a cue");
        }
        assert!(rx.try_recv().is_err(), "identify must not ask any sink");
        let after = presence.snapshot();
        assert_eq!(after.len(), before.len());
        for record in &before {
            let now = after
                .iter()
                .find(|r| r.device == record.device)
                .unwrap_or_else(|| panic!("{} record kept", record.device));
            assert_eq!(now, record, "{} presence/identity changed", record.device);
        }
    }

    #[tokio::test]
    async fn a_listen_grant_refuses_show_through_traversal_aliases_and_symlinks() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-listener-show-root", &[crate::mcp::Capability::Listen]);
        let vfs = d.kernel().vfs();
        vfs.write_all(std::path::Path::new("/config/midi/secret"), b"OUTSIDE PROFILE ROOT")
            .await
            .expect("write sibling file");
        vfs.symlink(
            std::path::Path::new("/config/midi/devices/escape"),
            std::path::Path::new("../secret"),
        )
        .await
        .expect("symlink outside profile root");
        vfs.symlink(
            std::path::Path::new("/config/midi/devices/alias"),
            std::path::Path::new("minibrute"),
        )
        .await
        .expect("symlink alias");
        vfs.write_all(
            std::path::Path::new("/config/midi/devices/bucket/S00.md"),
            b"bucket",
        )
        .await
        .expect("bucket directory");

        for argv in [
            vec![s("show"), s("minibrute")],
            vec![s("show"), s("timidity"), s("--raw")],
            vec![s("cat"), s("minibrute")],
            vec![s("show"), s("../secret")],
            vec![s("show"), s("a/b")],
            vec![s("show"), s("..")],
            vec![s("show"), s("/config/midi/devices/../secret")],
            vec![s("show"), s("escape")],
            vec![s("show"), s("alias")],
            vec![s("show"), s("bucket")],
        ] {
            let result = d.dispatch_midi(&argv, &c).await;
            let msg = result.message();
            assert!(!result.is_ok(), "{argv:?} should be refused: {msg}");
            assert!(msg.contains("denied") && msg.contains("'house'"), "{argv:?}: {msg}");
            assert!(
                !msg.contains("OUTSIDE PROFILE ROOT") && !msg.contains("MiniBrute"),
                "{argv:?} leaked profile content: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn a_listen_grant_gets_restricted_help_and_no_output_subcommand_help() {
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-listener-help", &[crate::mcp::Capability::Listen]);

        for argv in [vec![], vec![s("--help")], vec![s("-h")]] {
            let result = d.dispatch_midi(&argv, &c).await;
            let msg = result.message();
            assert!(result.is_ok(), "{argv:?}: {msg}");
            assert!(msg.contains("list"), "{argv:?} restricted help: {msg}");
            for hidden in ["show", "send", "identify", "panic"] {
                assert!(!msg.contains(hidden), "{argv:?} leaked {hidden}: {msg}");
            }
        }
        for leaf in ["show", "cat", "send", "identify", "panic"] {
            let result = d.dispatch_midi(&[s(leaf), s("--help")], &c).await;
            let msg = result.message();
            assert!(!result.is_ok(), "{leaf} --help should be refused: {msg}");
            assert!(msg.contains("denied") && msg.contains("'house'"), "{leaf}: {msg}");
        }
        for leaf in ["list", "ls"] {
            let result = d.dispatch_midi(&[s(leaf), s("--help")], &c).await;
            let msg = result.message();
            assert!(result.is_ok() && msg.contains("Usage:"), "{leaf} help: {msg}");
        }
    }

    #[tokio::test]
    async fn a_house_grant_keeps_full_midi_access() {
        let d = test_dispatcher_rc().await;
        let c = bound_caller(&d, "midi-house", &[crate::mcp::Capability::House]);
        let presence = d.kernel().midi_presence();
        let report = sink_report("keystep-pro", true, 100);
        let connection = report.sink.connection;
        presence.record(report).unwrap();
        let mut sub = cue_sub(&d);

        let help = d.dispatch_midi(&[s("--help")], &c).await;
        let msg = help.message();
        for leaf in ["list", "show", "send", "identify", "panic"] {
            assert!(msg.contains(leaf), "house help missing {leaf}: {msg}");
        }

        let result = d
            .dispatch_midi(&[s("send"), s("minibrute"), s("cc"), s("1"), s("74"), s("64")], &c)
            .await;
        assert!(result.is_ok(), "house send failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.device, "minibrute");
        assert_eq!(envelope.decoded().unwrap(), vec![(0, vec![0xB0, 74, 64])]);

        let result = d.dispatch_midi(&[s("panic"), s("minibrute")], &c).await;
        assert!(result.is_ok(), "house panic failed: {result:?}");
        let (envelope, _) = expect_control_cue(&mut sub);
        assert_eq!(envelope.decoded().unwrap().len(), 32);

        let sink = spawn_fake_sink(&d, connection, Ok(identity_reply()));
        let result = d.dispatch_midi(&[s("identify"), s("keystep-pro")], &c).await;
        assert!(result.is_ok(), "house identify failed: {result:?}");
        assert_eq!(sink.await.unwrap().expect("sink asked").0, "keystep-pro");
        assert!(presence.get("keystep-pro").unwrap().identity.is_some());
    }

    #[tokio::test]
    async fn other_music_grants_do_not_widen_or_open_midi() {
        let d = test_dispatcher_rc().await;
        let render_only = bound_caller(&d, "midi-render-only", &[crate::mcp::Capability::Render]);
        for argv in [vec![], vec![s("--help")], vec![s("list")], vec![s("show"), s("minibrute")]] {
            let result = d.dispatch_midi(&argv, &render_only).await;
            let msg = result.message();
            assert!(!result.is_ok(), "render-only {argv:?} should be refused: {msg}");
            assert!(msg.contains("'listen'") || msg.contains("'house'"), "{argv:?}: {msg}");
        }

        let mixed = bound_caller(
            &d,
            "midi-mixed",
            &[
                crate::mcp::Capability::Listen,
                crate::mcp::Capability::Render,
                crate::mcp::Capability::Transport,
            ],
        );
        let mut sub = cue_sub(&d);
        assert!(d.dispatch_midi(&[s("list")], &mixed).await.is_ok());
        for argv in [
            vec![s("send"), s("minibrute"), s("pc"), s("1"), s("5")],
            vec![s("identify"), s("minibrute")],
            vec![s("panic")],
        ] {
            let result = d.dispatch_midi(&argv, &mixed).await;
            let msg = result.message();
            assert!(!result.is_ok(), "{argv:?} allowed by mixed grants: {msg}");
            assert!(msg.contains("'house'"), "{argv:?}: {msg}");
        }
        assert!(sub.try_recv().is_none());

        let both = bound_caller(
            &d,
            "midi-house-listen",
            &[crate::mcp::Capability::House, crate::mcp::Capability::Listen],
        );
        let result = d
            .dispatch_midi(&[s("send"), s("minibrute"), s("pc"), s("1"), s("5")], &both)
            .await;
        assert!(result.is_ok(), "house+listen send failed: {result:?}");
        assert_eq!(expect_control_cue(&mut sub).0.decoded().unwrap(), vec![(0, vec![0xC0, 5])]);
    }

    #[tokio::test]
    async fn midi_uses_the_caller_context_loadout_not_another_actors() {
        let d = test_dispatcher_rc().await;
        let owner = bound_caller(&d, "midi-owner", &[crate::mcp::Capability::House]);
        let owner_ctx = owner.inv.context_id.expect("owner context");
        let intruder = caller_with_context(owner_ctx);
        let mut sub = cue_sub(&d);
        for argv in [
            vec![s("list")],
            vec![s("send"), s("minibrute"), s("cc"), s("1"), s("1"), s("1")],
        ] {
            let result = d.dispatch_midi(&argv, &intruder).await;
            let msg = result.message();
            assert!(!result.is_ok(), "{argv:?} spent another actor's loadout: {msg}");
            assert!(msg.contains("denied"), "{argv:?}: {msg}");
        }
        assert!(sub.try_recv().is_none());
    }
}
