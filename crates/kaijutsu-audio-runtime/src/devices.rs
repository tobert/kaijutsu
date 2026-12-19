//! Which local PCM devices audiod opens.
//!
//! Discovery reads the kernel's sound-card listing (`/proc/asound/cards` and
//! `/proc/asound/pcm`). Reading it opens no device, so it is cheap enough to
//! repeat every half second; that is how a rack switched on, a replug or a
//! renumbered card is noticed without a restart.
//!
//! A device is named by its card's id, not its index: `bluebox:0` is device 0
//! of the card ALSA calls `bluebox`, whatever number it got this boot. The
//! index is looked up again at every open.
//!
//! The policy is one `audio.toml`. Inputs are chosen by include patterns,
//! and exclude patterns win over them. The output is the first present match
//! in an ordered `prefer` list. MIDI ports have an exclude list.

use serde::Deserialize;

/// One PCM device of one sound card, as the kernel lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmEndpoint {
    /// The card's current index. It can change across replugs and boots.
    pub card_index: u32,
    /// The card's id, stable across renumbering: `bluebox`, `Generic_1`.
    pub card_id: String,
    /// The card's driver: `USB-Audio`, `HDA-Intel`.
    pub driver: String,
    /// The card's short name: `1010music bluebox`.
    pub card_name: String,
    /// The card's long name, which for USB includes its bus path.
    pub long_name: String,
    /// The device number on the card.
    pub device: u32,
    /// The device's name: `USB Audio`, `ALC1220 Analog`.
    pub device_name: String,
    pub playback: bool,
    pub capture: bool,
}

impl PcmEndpoint {
    /// The stable name: `<card id>:<device>`.
    pub fn key(&self) -> String {
        format!("{}:{}", self.card_id, self.device)
    }

    /// The cpal id to open now. `plughw` converts format and rate in ALSA, so
    /// the device's own config is used as is; it does not share the device.
    pub fn cpal_id(&self) -> String {
        format!("alsa:plughw:CARD={},DEV={}", self.card_index, self.device)
    }

    /// A display name: `1010music bluebox, USB Audio`.
    pub fn display(&self) -> String {
        format!("{}, {}", self.card_name, self.device_name)
    }

    fn haystacks(&self) -> [String; 6] {
        [
            self.key(),
            self.card_id.clone(),
            self.driver.clone(),
            self.card_name.clone(),
            self.long_name.clone(),
            self.device_name.clone(),
        ]
        .map(|s| s.to_lowercase())
    }

    /// True when `pattern` is `*` or a case-insensitive substring of the key,
    /// card id, driver, card name, long name or device name.
    pub fn matches(&self, pattern: &str) -> bool {
        let pattern = pattern.trim().to_lowercase();
        if pattern.is_empty() {
            return false;
        }
        pattern == "*" || self.haystacks().iter().any(|h| h.contains(&pattern))
    }
}

/// Parse `/proc/asound/cards` and `/proc/asound/pcm`. Lines that do not
/// parse are skipped: the listing is informational, and a device we cannot
/// read is a device we do not open.
pub fn parse_asound(cards: &str, pcm: &str) -> Vec<PcmEndpoint> {
    struct Card { index: u32, id: String, driver: String, name: String, long_name: String }
    let mut parsed: Vec<Card> = Vec::new();
    let mut lines = cards.lines().peekable();
    while let Some(line) = lines.next() {
        // ` 6 [bluebox        ]: USB-Audio - 1010music bluebox`
        let Some((index, rest)) = line.trim_start().split_once(' ') else { continue };
        let Ok(index) = index.parse::<u32>() else { continue };
        let Some(rest) = rest.trim_start().strip_prefix('[') else { continue };
        let Some((id, rest)) = rest.split_once(']') else { continue };
        let Some(rest) = rest.strip_prefix(':') else { continue };
        let (driver, name) = rest.trim().split_once(" - ").unwrap_or((rest.trim(), ""));
        let long_name = match lines.peek() {
            // The long name is the indented line under its card, never a card line.
            Some(next) if !next.trim_start().split(' ').next().is_some_and(|n| n.parse::<u32>().is_ok()) => {
                lines.next().unwrap_or_default().trim().to_string()
            }
            _ => String::new(),
        };
        parsed.push(Card {
            index,
            id: id.trim().to_string(),
            driver: driver.trim().to_string(),
            name: name.trim().to_string(),
            long_name,
        });
    }
    let mut endpoints = Vec::new();
    for line in pcm.lines() {
        // `06-00: USB Audio : USB Audio : playback 1 : capture 1`
        let Some((address, rest)) = line.split_once(':') else { continue };
        let Some((card, device)) = address.trim().split_once('-') else { continue };
        let (Ok(card), Ok(device)) = (card.parse::<u32>(), device.parse::<u32>()) else { continue };
        let Some(info) = parsed.iter().find(|c| c.index == card) else { continue };
        let fields: Vec<&str> = rest.split(" : ").map(str::trim).collect();
        let device_name = fields.get(1).or(fields.first()).copied().unwrap_or_default().to_string();
        let playback = fields.iter().any(|f| f.starts_with("playback"));
        let capture = fields.iter().any(|f| f.starts_with("capture"));
        endpoints.push(PcmEndpoint {
            card_index: card,
            card_id: info.id.clone(),
            driver: info.driver.clone(),
            card_name: info.name.clone(),
            long_name: info.long_name.clone(),
            device,
            device_name,
            playback,
            capture,
        });
    }
    endpoints
}

/// The PCM devices present now. Off Linux there is no listing, so nothing is
/// discovered and only the system output can be used.
pub fn scan() -> Result<Vec<PcmEndpoint>, String> {
    #[cfg(target_os = "linux")]
    {
        let cards = std::fs::read_to_string("/proc/asound/cards");
        let pcm = std::fs::read_to_string("/proc/asound/pcm");
        match (cards, pcm) {
            (Ok(cards), Ok(pcm)) => Ok(parse_asound(&cards, &pcm)),
            // With no card at all, ALSA may not create the pcm file.
            (Ok(cards), Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(parse_asound(&cards, "")),
            (Ok(_), Err(e)) => Err(format!("cannot read /proc/asound/pcm: {e}")),
            (Err(e), _) => Err(format!("cannot read /proc/asound/cards: {e}")),
        }
    }
    #[cfg(not(target_os = "linux"))]
    Ok(Vec::new())
}

/// The policy's file name in each client config layer.
pub const POLICY_FILE: &str = "audio.toml";

/// `prefer` entry that means the system's default output (PipeWire, Pulse,
/// or ALSA `default`), wherever that currently goes.
pub const SYSTEM_OUTPUT: &str = "system";

/// Include and exclude patterns. An exclude match always wins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Selector {
    pub include: Option<Vec<String>>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputPolicy {
    /// Patterns in order of preference; `system` names the system default.
    pub prefer: Option<Vec<String>>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PcmPolicy {
    pub inputs: Selector,
    pub output: OutputPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MidiPolicy {
    pub exclude: Vec<String>,
}

/// `audio.toml`. Omitted lists take the built-in defaults, which open the
/// USB audio devices and play through the system output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevicePolicy {
    pub pcm: PcmPolicy,
    pub midi: MidiPolicy,
}

/// Built-in input interest: USB audio cards, the rack's usual interfaces.
/// Onboard codecs and HDMI are left alone, because the desktop's sound server
/// normally owns them and capture would take the desk microphone.
pub const DEFAULT_INPUT_INCLUDE: &[&str] = &["usb-audio"];

impl DevicePolicy {
    pub fn parse(body: &str) -> Result<Self, String> {
        toml::from_str(body).map_err(|e| format!("invalid audio.toml: {e}"))
    }

    pub fn input_include(&self) -> Vec<String> {
        self.pcm.inputs.include.clone()
            .unwrap_or_else(|| DEFAULT_INPUT_INCLUDE.iter().map(|s| s.to_string()).collect())
    }

    pub fn output_prefer(&self) -> Vec<String> {
        self.pcm.output.prefer.clone().unwrap_or_else(|| vec![SYSTEM_OUTPUT.to_string()])
    }

    /// Why an input is or is not wanted: `Ok(pattern)` names the include that
    /// chose it; `Err` says which exclude refused it or that nothing included it.
    pub fn input_verdict(&self, endpoint: &PcmEndpoint) -> Result<String, String> {
        if !endpoint.capture {
            return Err("no capture".into());
        }
        if let Some(pattern) = self.pcm.inputs.exclude.iter().find(|p| endpoint.matches(p)) {
            return Err(format!("excluded by '{pattern}'"));
        }
        self.input_include().into_iter().find(|p| endpoint.matches(p))
            .ok_or_else(|| "not included".to_string())
    }

    /// The input endpoints to hold open, in listing order.
    pub fn wanted_inputs<'a>(&self, endpoints: &'a [PcmEndpoint]) -> Vec<&'a PcmEndpoint> {
        endpoints.iter().filter(|e| self.input_verdict(e).is_ok()).collect()
    }

    /// The output to use: the first `prefer` entry with a present match.
    /// Within one pattern, listing order breaks ties. `None` means no
    /// preferred output is present, so nothing sounds.
    pub fn choose_output(&self, endpoints: &[PcmEndpoint]) -> Option<OutputTarget> {
        for pattern in self.output_prefer() {
            if pattern.trim().eq_ignore_ascii_case(SYSTEM_OUTPUT) {
                let excluded = self.pcm.output.exclude.iter()
                    .any(|x| x.trim() == "*" || x.trim().eq_ignore_ascii_case(SYSTEM_OUTPUT));
                if excluded { continue; }
                return Some(OutputTarget::System);
            }
            let found = endpoints.iter().find(|e| {
                e.playback && e.matches(&pattern) && !self.pcm.output.exclude.iter().any(|x| e.matches(x))
            });
            if let Some(endpoint) = found {
                return Some(OutputTarget::Device(endpoint.clone()));
            }
        }
        None
    }

    pub fn midi_excluded(&self, client_name: &str, port_name: &str) -> Option<&str> {
        midi_pattern_hit(&self.midi.exclude, client_name, port_name)
    }
}

/// The first of `patterns` that is `*` or a case-insensitive substring of the
/// MIDI client or port name.
pub fn midi_pattern_hit<'a>(patterns: &'a [String], client_name: &str, port_name: &str) -> Option<&'a str> {
    let hay = [client_name.to_lowercase(), port_name.to_lowercase()];
    patterns.iter()
        .find(|p| {
            let p = p.trim().to_lowercase();
            !p.is_empty() && (p == "*" || hay.iter().any(|h| h.contains(&p)))
        })
        .map(String::as_str)
}

/// The MIDI exclusions in force, shared with the MIDI listener's thread,
/// which reads them only when ports appear or are rescanned.
#[derive(Debug, Default)]
pub(crate) struct MidiExclude(std::sync::RwLock<Vec<String>>);

impl MidiExclude {
    pub(crate) fn set(&self, patterns: Vec<String>) {
        let mut current = self.0.write().expect("MIDI exclude lock poisoned");
        if *current != patterns {
            tracing::info!(?patterns, "MIDI exclusions changed");
            *current = patterns;
        }
    }

    pub(crate) fn hit(&self, client_name: &str, port_name: &str) -> Option<String> {
        midi_pattern_hit(&self.0.read().expect("MIDI exclude lock poisoned"), client_name, port_name).map(str::to_string)
    }
}

/// The rate audiod asks of every device that offers it. Rack gear and USB
/// interfaces commonly run natively at 48 kHz and resample anything else
/// (the bluebox plays only 48 kHz WAV files and its 44.1 kHz USB audio
/// aliased before firmware 1.5.2). Its 44.1 kHz full-duplex wedged capture on
/// spaceghost, 2026-12-19.
pub const PREFERRED_RATE: u32 = 48_000;

/// Pick a stream config from what a device supports: [`PREFERRED_RATE`] when
/// any range offers it, at the default config's channel count if possible,
/// preferring f32 then i16 samples (the formats PCM capture decodes); else
/// the device's default config.
pub fn choose_config(
    supported: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
    default: cpal::SupportedStreamConfig,
) -> cpal::SupportedStreamConfig {
    let format_rank = |f: cpal::SampleFormat| match f {
        cpal::SampleFormat::F32 => 0,
        cpal::SampleFormat::I16 => 1,
        _ => 2,
    };
    supported.into_iter()
        .filter(|range| range.min_sample_rate() <= PREFERRED_RATE && PREFERRED_RATE <= range.max_sample_rate())
        .min_by_key(|range| (range.channels() != default.channels(), format_rank(range.sample_format())))
        .and_then(|range| range.try_with_sample_rate(PREFERRED_RATE))
        .unwrap_or(default)
}

/// Where cues sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// The system default output.
    System,
    Device(PcmEndpoint),
}

impl OutputTarget {
    /// The stable name reported in inventory.
    pub fn key(&self) -> String {
        match self {
            Self::System => SYSTEM_OUTPUT.to_string(),
            Self::Device(endpoint) => endpoint.key(),
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    const CARDS: &str = " 0 [PCH            ]: HDA-Intel - HDA Intel PCH
                      HDA Intel PCH at 0xde800000 irq 160
 3 [Generic_1      ]: HDA-Intel - HD-Audio Generic
                      HD-Audio Generic at 0xde180000 irq 158
 4 [K88            ]: USB-Audio - KeyLab mkII 88
                      Arturia KeyLab mkII 88 at usb-0000:14:00.0-1.3, full speed
 6 [bluebox        ]: USB-Audio - 1010music bluebox
                      1010music 1010music bluebox at usb-0000:16:00.0-1, full speed
";
    const PCM: &str = "00-03: HDMI 0 : HDMI 0 : playback 1
03-00: ALC1220 Analog : ALC1220 Analog : playback 1 : capture 1
03-02: ALC1220 Alt Analog : ALC1220 Alt Analog : capture 1
06-00: USB Audio : USB Audio : playback 1 : capture 1
";

    fn endpoints() -> Vec<PcmEndpoint> {
        parse_asound(CARDS, PCM)
    }

    fn keys(list: &[&PcmEndpoint]) -> Vec<String> {
        list.iter().map(|e| e.key()).collect()
    }

    #[test]
    fn the_listing_names_devices_by_card_id() {
        let all = endpoints();
        assert_eq!(all.len(), 4, "the MIDI-only KeyLab card has no PCM device");
        let bluebox = all.iter().find(|e| e.card_id == "bluebox").unwrap();
        assert_eq!(bluebox.key(), "bluebox:0");
        assert_eq!(bluebox.cpal_id(), "alsa:plughw:CARD=6,DEV=0");
        assert_eq!(bluebox.driver, "USB-Audio");
        assert_eq!(bluebox.card_name, "1010music bluebox");
        assert!(bluebox.long_name.contains("usb-0000:16:00.0-1"));
        assert_eq!(bluebox.device_name, "USB Audio");
        assert!(bluebox.capture && bluebox.playback);
        let hdmi = all.iter().find(|e| e.key() == "PCH:3").unwrap();
        assert!(hdmi.playback && !hdmi.capture);
        let alt = all.iter().find(|e| e.key() == "Generic_1:2").unwrap();
        assert!(alt.capture && !alt.playback);
    }

    #[test]
    fn a_renumbered_card_keeps_its_key_and_gets_a_new_open_id() {
        let cards = CARDS.replace(" 6 [bluebox", " 7 [bluebox");
        let pcm = PCM.replace("06-00", "07-00");
        let moved = parse_asound(&cards, &pcm);
        let bluebox = moved.iter().find(|e| e.card_id == "bluebox").unwrap();
        assert_eq!(bluebox.key(), "bluebox:0");
        assert_eq!(bluebox.cpal_id(), "alsa:plughw:CARD=7,DEV=0");
    }

    #[test]
    fn garbage_and_empty_listings_yield_nothing() {
        assert!(parse_asound("", "").is_empty());
        assert!(parse_asound("--- no soundcards ---\n", "").is_empty());
        assert!(parse_asound(CARDS, "zz-00: nonsense\n99-00: x : y : capture 1\n").is_empty());
    }

    #[test]
    fn default_inputs_are_usb_audio_only() {
        let policy = DevicePolicy::default();
        assert_eq!(keys(&policy.wanted_inputs(&endpoints())), ["bluebox:0"]);
    }

    #[test]
    fn exclude_wins_over_include() {
        let policy = DevicePolicy::parse("[pcm.inputs]\ninclude = [\"*\"]\nexclude = [\"alt analog\"]\n").unwrap();
        assert_eq!(keys(&policy.wanted_inputs(&endpoints())), ["Generic_1:0", "bluebox:0"]);
        assert_eq!(
            policy.input_verdict(endpoints().iter().find(|e| e.key() == "Generic_1:2").unwrap()),
            Err("excluded by 'alt analog'".into())
        );
        let none = DevicePolicy::parse("[pcm.inputs]\nexclude = [\"bluebox\"]\n").unwrap();
        assert!(none.wanted_inputs(&endpoints()).is_empty());
    }

    #[test]
    fn output_takes_the_first_present_preference() {
        let all = endpoints();
        let policy = DevicePolicy::parse("[pcm.output]\nprefer = [\"bluebox\", \"system\"]\n").unwrap();
        assert_eq!(policy.choose_output(&all).map(|t| t.key()), Some("bluebox:0".into()));
        let without: Vec<_> = all.iter().filter(|e| e.card_id != "bluebox").cloned().collect();
        assert_eq!(policy.choose_output(&without), Some(OutputTarget::System));
        let strict = DevicePolicy::parse("[pcm.output]\nprefer = [\"bluebox\"]\n").unwrap();
        assert_eq!(strict.choose_output(&without), None, "no fallback unless one is listed");
        assert_eq!(DevicePolicy::default().choose_output(&all), Some(OutputTarget::System));
        let excluded = DevicePolicy::parse("[pcm.output]\nprefer = [\"usb\"]\nexclude = [\"bluebox\"]\n").unwrap();
        assert_eq!(excluded.choose_output(&all), None);
        let no_system = DevicePolicy::parse("[pcm.output]\nprefer = [\"system\"]\nexclude = [\"*\"]\n").unwrap();
        assert_eq!(no_system.choose_output(&all), None, "excluding everything excludes the system output too");
    }

    #[test]
    fn capture_only_devices_are_never_outputs() {
        let policy = DevicePolicy::parse("[pcm.output]\nprefer = [\"alt analog\"]\n").unwrap();
        assert_eq!(policy.choose_output(&endpoints()), None);
    }

    #[test]
    fn unknown_keys_are_refused_so_typos_are_loud() {
        assert!(DevicePolicy::parse("[pcm.input]\ninclude = [\"*\"]\n").is_err());
        assert!(DevicePolicy::parse("[pcm.inputs]\ninclde = [\"*\"]\n").is_err());
        assert_eq!(DevicePolicy::parse("").unwrap(), DevicePolicy::default());
    }

    fn range(channels: u16, min: u32, max: u32, format: cpal::SampleFormat) -> cpal::SupportedStreamConfigRange {
        cpal::SupportedStreamConfigRange::new(channels, min, max, cpal::SupportedBufferSize::Unknown, format)
    }

    #[test]
    fn configs_prefer_48k_at_the_default_channel_count() {
        use cpal::SampleFormat::{F32, I16, I32};
        let default = cpal::SupportedStreamConfig::new(2, 44_100, cpal::SupportedBufferSize::Unknown, I32);
        // The bluebox through plughw: 1-32 channels, 4 kHz-768 kHz, every format.
        let plug = [range(2, 4_000, 768_000, I32), range(2, 4_000, 768_000, I16), range(2, 4_000, 768_000, F32), range(1, 4_000, 768_000, F32)];
        let chosen = choose_config(plug, default.clone());
        assert_eq!((chosen.sample_rate(), chosen.channels(), chosen.sample_format()), (48_000, 2, F32));
        // A device without 48 kHz keeps its default.
        let only_44 = [range(2, 44_100, 44_100, F32)];
        assert_eq!(choose_config(only_44, default.clone()), default);
        // 48 kHz at another channel count beats no 48 kHz at all.
        let mono_48 = [range(2, 44_100, 44_100, F32), range(1, 48_000, 48_000, I16)];
        let chosen = choose_config(mono_48, default);
        assert_eq!((chosen.sample_rate(), chosen.channels()), (48_000, 1));
    }

    #[test]
    fn midi_exclusion_matches_client_or_port_names() {
        let policy = DevicePolicy::parse("[midi]\nexclude = [\"midi through\"]\n").unwrap();
        assert_eq!(policy.midi_excluded("Midi Through", "Midi Through Port-0"), Some("midi through"));
        assert_eq!(policy.midi_excluded("KeyStep Pro", "KeyStep Pro MIDI 1"), None);
    }
}
