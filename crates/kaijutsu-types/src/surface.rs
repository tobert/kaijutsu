//! Typed surface control and telemetry domain types (`surface.capnp`).
//!
//! Pure value types shared by `kaijutsu-wire` (marshalling `surface.capnp`),
//! `kaijutsu-server` (bridging `kaijutsu-surface` SSH channels), `kaijutsu-kernel`
//! (`SurfaceRegistry` and `kj surface`), and `kaijutsu-android-core`.

use serde::{Deserialize, Serialize};

/// Hardware / role category of a connected surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    #[default]
    Stand,
    Tablet,
    Display,
    Other,
}

impl SurfaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stand => "stand",
            Self::Tablet => "tablet",
            Self::Display => "display",
            Self::Other => "other",
        }
    }
}

/// Active screen mode on a surface. Remote commands apply only in
/// [`SurfaceMode::StandMusic`] or [`SurfaceMode::StandWatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceMode {
    #[default]
    Chat,
    StandMusic,
    StandWatch,
    Contexts,
    Ledger,
    Background,
}

impl SurfaceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::StandMusic => "stand_music",
            Self::StandWatch => "stand_watch",
            Self::Contexts => "contexts",
            Self::Ledger => "ledger",
            Self::Background => "background",
        }
    }

    pub fn is_stand_mode(&self) -> bool {
        matches!(self, Self::StandMusic | Self::StandWatch)
    }
}

/// Device reading / paper display mode (e.g. Lenovo ZUI Reading Mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceReadingMode {
    #[default]
    Off,
    Color,
    BlackWhite,
}

impl SurfaceReadingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Color => "color",
            Self::BlackWhite => "bw",
        }
    }
}

/// Stand window brightness preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceBrightnessMode {
    #[default]
    Auto,
    Dim,
    Medium,
    Bright,
    Max,
}

impl SurfaceBrightnessMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dim => "50%",
            Self::Medium => "75%",
            Self::Bright => "90%",
            Self::Max => "100%",
        }
    }
}

/// Disposition when stopping a remote CAS audio clip capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceRecordStopAction {
    #[default]
    Save,
    Send,
    Discard,
}

impl SurfaceRecordStopAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Send => "send",
            Self::Discard => "discard",
        }
    }
}

/// Target page for `turnPage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfacePageTarget {
    Next,
    Prev,
    Page { page: u32 },
}

/// Display settings update (all fields optional; omitted fields are left unchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SurfaceDisplayUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reading_mode: Option<SurfaceReadingMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness: Option<SurfaceBrightnessMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staff_scale_pct: Option<u16>,
}

/// Remote CAS audio clip recording command (double-gated on device).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SurfaceRecordCommand {
    Start { max_secs: u16 },
    Stop { action: SurfaceRecordStopAction },
}

/// Typed surface command matching `surface.capnp:SurfaceCommand`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SurfaceCommand {
    OpenContext { target: String },
    SelectChart { chart_key: String, force: bool },
    SelectPart { voice_id: String },
    TurnPage { target: SurfacePageTarget },
    SetPinned { pinned: bool },
    ShowCue { text: String, duration_secs: u16 },
    SetDisplay(SurfaceDisplayUpdate),
    SetAudioMonitor { enabled: bool },
    Record(SurfaceRecordCommand),
}

impl SurfaceCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::OpenContext { .. } => "context",
            Self::SelectChart { .. } => "chart",
            Self::SelectPart { .. } => "part",
            Self::TurnPage { .. } => "page",
            Self::SetPinned { .. } => "pin",
            Self::ShowCue { .. } => "cue",
            Self::SetDisplay(_) => "display",
            Self::SetAudioMonitor { .. } => "monitor",
            Self::Record(_) => "record",
        }
    }
}

/// Handshake metadata sent when a surface attaches (`surface.capnp:SurfaceHello`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SurfaceHello {
    pub instance: String,
    pub kind: SurfaceKind,
    pub label: String,
    pub initial_aliases: Vec<String>,
    pub initial_state: SurfaceState,
}

/// Live read-only surface state snapshot (`surface.capnp:SurfaceState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceState {
    pub mode: SurfaceMode,
    pub context_id: Option<String>,
    pub context_label: Option<String>,
    pub active_chart_key: Option<String>,
    pub active_chart_title: Option<String>,
    pub active_part: Option<String>,
    pub current_page: u32,
    pub total_pages: u32,
    pub pinned: bool,
    pub staff_scale_pct: u16,
    pub reading_mode: SurfaceReadingMode,
    pub brightness_mode: SurfaceBrightnessMode,
    pub audio_monitor_enabled: bool,
    pub remote_mic_armed: bool,
    pub recording: bool,
    /// Battery percentage (`0..=100`), or `-1` when unavailable.
    pub battery_pct: i8,
    pub charging: bool,
    pub display_hz: u16,
}

impl Default for SurfaceState {
    fn default() -> Self {
        Self {
            mode: SurfaceMode::Chat,
            context_id: None,
            context_label: None,
            active_chart_key: None,
            active_chart_title: None,
            active_part: None,
            current_page: 0,
            total_pages: 0,
            pinned: false,
            staff_scale_pct: 105,
            reading_mode: SurfaceReadingMode::Off,
            brightness_mode: SurfaceBrightnessMode::Auto,
            audio_monitor_enabled: false,
            remote_mic_armed: false,
            recording: false,
            battery_pct: -1,
            charging: false,
            display_hz: 60,
        }
    }
}

/// Outcome reported by a surface for `applyCommand`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceCommandOutcome {
    Applied {
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    NotInStandMode,
    HeldLocal {
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    MicNotArmed,
    GatedLocal,
    Rejected {
        detail: String,
    },
    OutcomeUnknown,
}

impl SurfaceCommandOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Applied { .. } => "applied",
            Self::NotInStandMode => "not_in_stand_mode",
            Self::HeldLocal { .. } => "held_local",
            Self::MicNotArmed => "mic_not_armed",
            Self::GatedLocal => "gated_local",
            Self::Rejected { .. } => "rejected",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Applied { detail } | Self::HeldLocal { detail } => detail.as_deref(),
            Self::Rejected { detail } => Some(detail.as_str()),
            _ => None,
        }
    }
}

/// Full reply returned by `SurfaceClient.applyCommand`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceCommandReply {
    pub outcome: SurfaceCommandOutcome,
    pub state: Option<SurfaceState>,
}
