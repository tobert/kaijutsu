//! "What model does this context play?" Read the context's own slots;
//! nothing else answers.
//!
//! A model call in context K runs on K's `model` slot. A context with no
//! performer, or one with no `model` slot, has no model. No character slot,
//! `backend_models` row or registry default stands in.

use kaijutsu_types::ContextId;

use crate::kernel_db::{ContextSlotRow, KernelDb, KernelDbError, KernelDbResult};
use crate::llm::{BackendKind, SlotTunables};

/// The slot role a context's chat model runs on: the character's one model,
/// copied when the context is made.
pub const MODEL: &str = "model";

/// The slot role a fork's distillation runs on.
pub const DISTILL: &str = "distill";

/// The slot role that reads images for a character: the model of its
/// description shadow (`docs/contexts.md`).
pub const IMAGE: &str = "image";

/// The slot role that reads audio for a character.
pub const AUDIO: &str = "audio";

/// The slot role that reads video for a character.
pub const VIDEO: &str = "video";

/// The slot role that produces short UI glosses (commands, user prompts, asks)
/// for a character (`gpt-plan/gpt-6-luna`, `nagaya/lfm3-omni`, etc.).
pub const SUMMARIZER: &str = "summarizer";

/// The roles a character's slots may hold: `distill` (a cheaper model for
/// `kj fork --compact` and `kj drift pull|merge`), `image` / `audio` /
/// `video` (the models that read media for the character), and `summarizer`
/// (a small fast omni/text model for UI glosses). The character's
/// chat model (or a guardian character's judging model) is its one model
/// (`character_models`), not a slot.
pub const CHARACTER_SLOT_ROLES: &[&str] = &[
    DISTILL,
    IMAGE,
    AUDIO,
    VIDEO,
    SUMMARIZER,
];

/// The backend kind of a council server. A slot on such a backend names a
/// served model, needs no `max_tokens`, and is never a chat model.
pub const COUNCIL_BACKEND_KIND: &str = "council";

/// Whether a backend of `kind` is a council server.
pub fn is_council_kind(kind: &str) -> bool {
    kind == COUNCIL_BACKEND_KIND
}

/// Refuses a character slot `role` other than [`CHARACTER_SLOT_ROLES`],
/// naming the verb that holds what the role meant.
pub fn refuse_character_slot_role(role: &str, character: &str) -> Result<(), String> {
    if CHARACTER_SLOT_ROLES.contains(&role) {
        return Ok(());
    }
    if role == crate::council::gate::GATE {
        return Err(format!(
            "a character holds no `gate` slot: bind a guardian character with \
             `kj character set '{character}' --guardian '<guardian>'` or \
             `kj context set '<ctx>' --guardian '<guardian>'` (create a guardian with \
             `kj character create '<name>' --rc guardian --model '<backend>/<model>'`)"
        ));
    }
    if role == crate::council::shadow::JUDGE {
        return Err(
            "a character holds no `judge` slot: the judge is a character, `judge` on a shipped host. \
             `kj character model set judge '<council-backend>/<model>'` gives it its council server, and \
             `judge = \"judge\"` in the council block names it"
                .to_string(),
        );
    }
    Err(format!(
        "a character has one model; `kj character model set '{character}' '<backend>/<model>'`. \
         A character's slots are `distill`, `image`, `audio`, `video`, and `summarizer`, not `{role}`"
    ))
}

/// The model a context runs, copied from its `model` slot.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextModel {
    pub character: String,
    /// Backend NAME, the registry key.
    pub backend: String,
    pub model: String,
    pub max_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// The slot's optional parameters. `max_tokens` is not repeated here.
    pub tunables: SlotTunables,
}

/// Why a context has no model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoModelReason {
    /// The context has no performer.
    NoContextCharacter,
    /// The context's slots have none for the role.
    NoSlot,
    /// The role's slot is on a council server and has no `max_tokens`, which
    /// a chat turn needs: a judge's model, which only answers the gate.
    /// `model` is `<backend>/<model>`.
    NoMaxTokens { model: String },
}

/// A context, or a role of it, that has no model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoModel {
    /// `label (short-id)` of the context.
    pub context: String,
    /// The context as a `kj` argument: its label, or its short id.
    pub context_ref: String,
    pub character: Option<String>,
    /// The performer now has what the role copies when a context is made:
    /// its model for `model`; a `distill` slot or its model for `distill`;
    /// the slot itself for any other role. Rotating
    /// the context then fills the role.
    pub rotation_fills: bool,
    /// The role looked up: `model`, `gate` or `distill`.
    pub role: String,
    pub reason: NoModelReason,
    /// The context is an MCP session (its parent is an MCP hub), whose client
    /// brings its own model.
    pub mcp_session: bool,
}

impl NoModel {
    /// The role `role` of `bound`'s context, whose slot is on a council
    /// server and has no `max_tokens`.
    pub fn no_max_tokens(bound: &BoundSlot, role: &str) -> Self {
        NoModel {
            context: bound.context.clone(),
            context_ref: bound.context_ref.clone(),
            character: Some(bound.character.clone()),
            rotation_fills: false,
            role: role.to_string(),
            reason: NoModelReason::NoMaxTokens { model: format!("{}/{}", bound.backend, bound.slot.model) },
            mcp_session: false,
        }
    }

    /// One line for `kj context create`, `kj context rotate` and `kj context info`.
    /// `None` for an MCP session with no `model` slot, whose client brings its
    /// own model.
    pub fn notice(&self) -> Option<String> {
        if self.mcp_session && self.reason == NoModelReason::NoSlot {
            return None;
        }
        Some(self.line())
    }

    /// The verb that gives `character`'s role `model` a `max_tokens`.
    fn max_tokens_fix(&self, character: &str, model: &str) -> String {
        if self.role == MODEL {
            format!("`kj character model set '{character}' '{model}' --max-tokens '<n>'`")
        } else {
            format!("`kj character slot set '{character}' '{}' '{model}' --max-tokens '<n>'`", self.role)
        }
    }

    /// The line itself, for any context.
    pub fn line(&self) -> String {
        let character = self.character.as_deref().unwrap_or("its character");
        match &self.reason {
            NoModelReason::NoContextCharacter => {
                format!("{} has no performer, so it runs no model", self.context)
            }
            NoModelReason::NoMaxTokens { model } => format!(
                "{} runs no {} turn: {model} has no max_tokens; {}, then `kj context rotate '{}'`",
                self.context, self.role, self.max_tokens_fix(character, model), self.context_ref
            ),
            NoModelReason::NoSlot if self.rotation_fills && self.role == MODEL => format!(
                "{} has no model: it was made before {character} had one; `kj context rotate '{}'` copies \
                 {character}'s model",
                self.context, self.context_ref
            ),
            NoModelReason::NoSlot if self.rotation_fills => format!(
                "{} has no {} slot: it was made before {character} had one to copy; `kj context rotate '{}'` \
                 copies it",
                self.context, self.role, self.context_ref
            ),
            NoModelReason::NoSlot if self.role == MODEL => format!(
                "{} has no model: {character} has no model; `kj character model set '{character}' \
                 '<backend>/<model>'`, then `kj context rotate`",
                self.context
            ),
            NoModelReason::NoSlot if self.role == DISTILL => format!(
                "{} has no {DISTILL} slot: {character} has no {DISTILL} slot and no chat model",
                self.context
            ),
            NoModelReason::NoSlot => format!(
                "{} has no {} slot: {character} has no model and no {} slot",
                self.context, self.role, self.role
            ),
        }
    }

    /// The refusal for a model turn: the character, the role and the fix.
    pub fn refusal(&self) -> String {
        self.refusal_as("runs no model")
    }

    /// The refusal for a call that needs the role's slot, with `what` saying
    /// what the context cannot do ("runs no model", "cannot distill"). It
    /// leads with the cause and the fix: an error block's summary keeps only
    /// the first 200 characters.
    pub fn refusal_as(&self, what: &str) -> String {
        let character = self.character.as_deref().unwrap_or("(none)");
        match &self.reason {
            NoModelReason::NoContextCharacter => format!(
                "{} has no performer, so it {what}. Start one: \
                 `kj context create '<character>' [--name <label>]`",
                self.context
            ),
            NoModelReason::NoMaxTokens { model } => format!(
                "{} {what}: its {} slot {model} has no max_tokens. Fix: {}, then `kj context rotate '{}'`",
                self.context, self.role, self.max_tokens_fix(character, model), self.context_ref
            ),
            NoModelReason::NoSlot if self.rotation_fills && self.role == MODEL => format!(
                "{} {what}: it was made before character {character} had a model. Fix: `kj context rotate '{}'`",
                self.context, self.context_ref
            ),
            NoModelReason::NoSlot if self.rotation_fills => format!(
                "{} {what}: it was made before character {character} had a {} model to copy. Fix: \
                 `kj context rotate '{}'`",
                self.context, self.role, self.context_ref
            ),
            NoModelReason::NoSlot if self.role == MODEL => format!(
                "{} {what}: character {character} has no model. Fix: `kj character model set '{character}' \
                 '<backend>/<model>'`, then `kj context rotate`",
                self.context
            ),
            NoModelReason::NoSlot if self.role == DISTILL => format!(
                "{} {what}: character {character} has no {DISTILL} slot and no chat model. Fix: \
                 `kj character slot set '{character}' '{DISTILL}' '<backend>/<model>'`, then `kj context rotate '{}'`",
                self.context, self.context_ref
            ),
            NoModelReason::NoSlot => format!(
                "{} {what}: character {character} has no {} slot and no model. Fix: `kj character model set`, \
                 then `kj context rotate`",
                self.context, self.role
            ),
        }
    }
}

/// The context `context_id` as a `kj` argument: its label, or its short id.
fn context_ref(db: &KernelDb, context_id: ContextId) -> KernelDbResult<String> {
    Ok(db.get_context(context_id)?.and_then(|row| row.label).unwrap_or_else(|| context_id.short()))
}

/// Whether `principal`'s sheet now holds what `role` copies when a context
/// is made ([`NoModel::rotation_fills`]).
fn character_fills(db: &KernelDb, principal: kaijutsu_types::PrincipalId, role: &str) -> KernelDbResult<bool> {
    let model = db.get_character_model(principal)?;
    match role {
        MODEL => Ok(model.is_some()),
        DISTILL => {
            if db.get_character_slot(principal, DISTILL)?.is_some() {
                return Ok(true);
            }
            Ok(model.is_some())
        }
        _ => Ok(db.get_character_slot(principal, role)?.is_some()),
    }
}

/// A role's answer on a context.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Public return enum; variants carry owned resolution metadata
pub enum ContextModelLookup {
    Model(ContextModel),
    None(NoModel),
}

impl ContextModelLookup {
    /// The model, or the refusal text.
    pub fn into_model(self) -> Result<ContextModel, String> {
        match self {
            Self::Model(m) => Ok(m),
            Self::None(n) => Err(n.refusal()),
        }
    }
}

fn corrupt(what: String) -> KernelDbError {
    KernelDbError::Validation(what)
}

/// The slot of `role` in context `context_id`, with the names around it.
/// `role` is [`MODEL`] for the chat model, or `gate` or `distill`.
pub fn role_slot(db: &KernelDb, context_id: ContextId, role: &str) -> KernelDbResult<RoleSlot> {
    let context = db.context_name(context_id);
    let context_ref = context_ref(db, context_id)?;
    let Some(row) = db.context_character(context_id)? else {
        return Ok(RoleSlot::None(NoModel {
            context,
            context_ref,
            character: None,
            rotation_fills: false,
            role: role.to_string(),
            reason: NoModelReason::NoContextCharacter,
            mcp_session: false,
        }));
    };
    let character = db
        .get_character(row.principal_id)?
        .map(|c| c.name)
        .unwrap_or_else(|| row.principal_id.to_string());
    let Some(slot) = db.context_slot(context_id, role)? else {
        return Ok(RoleSlot::None(NoModel {
            context,
            context_ref,
            character: Some(character),
            rotation_fills: character_fills(db, row.principal_id, role)?,
            role: role.to_string(),
            reason: NoModelReason::NoSlot,
            mcp_session: db.is_mcp_session(context_id)?,
        }));
    };
    let backend = db
        .get_backend(slot.backend_id)?
        .ok_or_else(|| corrupt(format!("context {context} slot {role} names a backend that does not exist")))?;
    let kind = BackendKind::parse(&backend.kind).map_err(corrupt)?;
    Ok(RoleSlot::Slot(BoundSlot {
        context,
        context_ref,
        character,
        backend: backend.name,
        kind,
        slot,
    }))
}

/// A context slot with the names a caller reports.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSlot {
    /// `label (short-id)` of the context.
    pub context: String,
    /// The context as a `kj` argument: its label, or its short id.
    pub context_ref: String,
    pub character: String,
    /// Backend NAME.
    pub backend: String,
    kind: BackendKind,
    pub slot: ContextSlotRow,
}

impl BoundSlot {
    /// The kind of the slot's backend.
    pub(crate) fn kind(&self) -> BackendKind {
        self.kind
    }

    pub(crate) fn is_gate_only(&self) -> bool {
        self.kind == BackendKind::Council
            && self.slot.max_tokens.is_none()
            && self.slot.decide.is_none()
    }

    /// The limit for a generation request. A backend that does not send a
    /// limit ignores even a configured value, and a `--decide` model slot
    /// samples no tokens.
    pub(crate) fn request_max_tokens(&self, role: &str) -> KernelDbResult<Option<u64>> {
        if !self.kind.sends_output_limit() || (role == MODEL && self.slot.decide.is_some()) {
            return Ok(None);
        }
        non_negative(self.slot.max_tokens).filter(|m| *m > 0).map(Some).ok_or_else(|| {
            corrupt(format!("context {} slot {role} has no max_tokens, which backend {} requires", self.context, self.backend))
        })
    }
}

/// What [`role_slot`] found.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Public return enum; variants carry owned resolution metadata
pub enum RoleSlot {
    Slot(BoundSlot),
    None(NoModel),
}

fn non_negative(value: Option<i64>) -> Option<u64> {
    value.and_then(|v| u64::try_from(v).ok())
}

/// The shell output context `context_id`'s model reads whole, in KiB: its
/// [`MODEL`] slot's `preview_kib`. `None` when the context has no model slot
/// or the slot sets none, and the kernel default applies.
pub fn preview_kib(db: &KernelDb, context_id: ContextId) -> KernelDbResult<Option<u64>> {
    Ok(db.context_slot(context_id, MODEL)?.and_then(|slot| non_negative(slot.preview_kib)))
}

/// The model context `context_id` runs, from its [`MODEL`] slot. A slot on a
/// council server with no `max_tokens` runs no chat turn. `Err` is a fault
/// reading the slot or a missing `max_tokens` on a backend that requires it.
pub fn context_model(db: &KernelDb, context_id: ContextId) -> KernelDbResult<ContextModelLookup> {
    match role_slot(db, context_id, MODEL)? {
        RoleSlot::None(none) => Ok(ContextModelLookup::None(none)),
        RoleSlot::Slot(bound) if bound.is_gate_only() => {
            Ok(ContextModelLookup::None(NoModel::no_max_tokens(&bound, MODEL)))
        }
        RoleSlot::Slot(bound) => {
            let slot = &bound.slot;
            let max_tokens = bound.request_max_tokens(MODEL)?;
            Ok(ContextModelLookup::Model(ContextModel {
                character: bound.character.clone(),
                backend: bound.backend.clone(),
                model: slot.model.clone(),
                max_tokens,
                context_window: non_negative(slot.context_window),
                tunables: SlotTunables {
                    max_tokens: None,
                    hosted: db.context_slot_hosted_tools(context_id, MODEL)?,
                    temperature: slot.temperature,
                    top_p: slot.top_p,
                    effort: slot.effort.clone(),
                    thinking_budget: non_negative(slot.thinking_budget),
                    thinking_style: slot.thinking_style.clone(),
                    verbosity: slot.verbosity.clone(),
                    reasoning_summary: slot.reasoning_summary.clone(),
                    replay_phase: slot.replay_phase.clone(),
                    decide: slot.decide.clone(),
                },
            }))
        }
    }
}

/// Target `(backend, model)` bound to a context's media slot (`image`, `audio`, or `video`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSlotTarget {
    pub role: &'static str,
    pub backend: String,
    pub model: String,
}

impl MediaSlotTarget {
    pub fn maker(&self) -> String {
        format!("{}/{}", self.backend, self.model)
    }
}

/// Media slot bindings for a live turn, read from `context_slots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMediaSlots {
    pub turn_backend: Option<String>,
    pub turn_model: Option<String>,
    pub image: Option<MediaSlotTarget>,
    pub audio: Option<MediaSlotTarget>,
    pub video: Option<MediaSlotTarget>,
}

impl TurnMediaSlots {
    /// Target media slot for `media_type`, if it is `image/*`, `audio/*`, or `video/*`.
    pub fn slot_for_mime(&self, media_type: &str) -> (&'static str, Option<&MediaSlotTarget>) {
        if media_type.starts_with("image/") {
            (IMAGE, self.image.as_ref())
        } else if media_type.starts_with("audio/") {
            (AUDIO, self.audio.as_ref())
        } else if media_type.starts_with("video/") {
            (VIDEO, self.video.as_ref())
        } else {
            ("media", None)
        }
    }

    /// Send media to the turn's own model where no slot names another.
    ///
    /// Every provider writes a marker for audio its model cannot read, so
    /// audio always goes. `reads_images` says whether images do too: a server
    /// whose models are not known to read them may refuse the whole request.
    pub fn default_to_turn_model(&mut self, reads_images: bool) {
        let (Some(backend), Some(model)) = (&self.turn_backend, &self.turn_model) else { return };
        let own = |role| MediaSlotTarget { role, backend: backend.clone(), model: model.clone() };
        if self.audio.is_none() {
            self.audio = Some(own(AUDIO));
        }
        if self.image.is_none() && reads_images {
            self.image = Some(own(IMAGE));
        }
    }

    /// Whether `target` names the same backend and model as the turn's `model` slot.
    pub fn matches_turn_model(&self, target: &MediaSlotTarget) -> bool {
        self.turn_backend.as_deref() == Some(target.backend.as_str())
            && self.turn_model.as_deref() == Some(target.model.as_str())
    }
}

/// Read a context's `model`, `image`, `audio`, and `video` slot bindings for turn-path media routing.
pub fn turn_media_slots(db: &KernelDb, context_id: ContextId) -> KernelDbResult<TurnMediaSlots> {
    let read_pair = |role: &str| -> KernelDbResult<Option<(String, String)>> {
        let Some(slot) = db.context_slot(context_id, role)? else {
            return Ok(None);
        };
        let Some(backend) = db.get_backend(slot.backend_id)? else {
            return Ok(None);
        };
        Ok(Some((backend.name, slot.model)))
    };
    let (turn_backend, turn_model) = match read_pair(MODEL)? {
        Some((b, m)) => (Some(b), Some(m)),
        None => (None, None),
    };
    let media_target = |role: &'static str| -> KernelDbResult<Option<MediaSlotTarget>> {
        Ok(read_pair(role)?.map(|(backend, model)| MediaSlotTarget { role, backend, model }))
    };
    Ok(TurnMediaSlots {
        turn_backend,
        turn_model,
        image: media_target(IMAGE)?,
        audio: media_target(AUDIO)?,
        video: media_target(VIDEO)?,
    })
}

/// Where a context's guardian binding came from (most specific wins:
/// context -> performer -> nearest supervisor ancestor -> gate.toml).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardianSource {
    /// Bound directly on the context (`contexts.guardian_id`).
    Context,
    /// Inherited from the context's performer (`characters.guardian_id`).
    Performer(String),
    /// Inherited from a supervisor context (`contexts.guardian_id` along the supervisor edge).
    Supervisor(String),
    /// Declared in `gate.toml` (`[guardian]`, `[rc.<dir>.guardian]`, `[root.guardian]`, or `[character.<name>.guardian]`).
    GateConfig(String),
}

impl std::fmt::Display for GuardianSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Context => f.write_str("context"),
            Self::Performer(name) => write!(f, "performer ({name})"),
            Self::Supervisor(label) => write!(f, "supervisor ({label})"),
            Self::GateConfig(section) => write!(f, "gate.toml {section}"),
        }
    }
}

/// A live guardian character resolved to its current backend, model, and tunables.
/// Read live on every gate decision so changes to the guardian's model or binding
/// take effect immediately without context rotation.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedGuardian {
    pub guardian_id: kaijutsu_types::PrincipalId,
    pub guardian_name: String,
    pub source: GuardianSource,
    pub backend: String,
    pub backend_kind: BackendKind,
    pub backend_url: Option<String>,
    pub model: String,
    pub max_tokens: Option<u64>,
    pub tunables: SlotTunables,
}

impl ResolvedGuardian {
    /// Maximum output tokens to send on a chat-guardian request.
    /// Fails if the backend requires an output limit and neither the guardian's
    /// model row nor its `backend_models` row sets `max_tokens`.
    pub fn request_max_tokens(&self) -> Result<Option<u64>, String> {
        match self.max_tokens {
            Some(n) => Ok(Some(n)),
            None if !self.backend_kind.requires_slot_output_limit() => Ok(None),
            None => Err(format!(
                "guardian `{}` model `{}/{}` has no max_tokens; set it with \
                 `kj character model set '{}' '{}/{}' --max-tokens '<n>'`",
                self.guardian_name, self.backend, self.model,
                self.guardian_name, self.backend, self.model
            )),
        }
    }
}

/// Result of resolving which guardian character judges a context.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Public return enum; variants carry owned resolution metadata
pub enum GuardianLookup {
    /// No guardian character is bound on the context, its performer, or its supervisor chain.
    None,
    /// A live guardian character with a configured model.
    Resolved(ResolvedGuardian),
    /// A guardian character is bound, but cannot judge right now (retired, missing model, etc.).
    Misconfigured {
        guardian_name: String,
        source: GuardianSource,
        reason: String,
    },
}

/// Resolve a guardian character by `guardian_id` to its live backend, model, and tunables.
pub fn resolve_guardian_character(
    db: &KernelDb,
    guardian_id: kaijutsu_types::PrincipalId,
    source: GuardianSource,
) -> KernelDbResult<GuardianLookup> {
    let Some(sheet) = db.get_character(guardian_id)? else {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: guardian_id.short(),
            source,
            reason: format!("guardian character {} does not exist", guardian_id.short()),
        });
    };
    if sheet.retired_at.is_some() {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: sheet.name.clone(),
            source,
            reason: format!("guardian character `{}` is retired", sheet.name),
        });
    }
    if sheet.root {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: sheet.name.clone(),
            source,
            reason: format!("guardian character `{}` is a root character and runs no model", sheet.name),
        });
    }
    let Some(char_model) = db.get_character_model(guardian_id)? else {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: sheet.name.clone(),
            source,
            reason: format!(
                "guardian character `{}` has no model; run `kj character model set '{}' '<backend>/<model>'`",
                sheet.name, sheet.name
            ),
        });
    };
    let Some(backend) = db.get_backend(char_model.backend_id)? else {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: sheet.name.clone(),
            source,
            reason: format!(
                "guardian character `{}` points at missing backend {}",
                sheet.name, char_model.backend_id
            ),
        });
    };
    let backend_kind = match BackendKind::parse(&backend.kind) {
        Ok(k) => k,
        Err(e) => {
            return Ok(GuardianLookup::Misconfigured {
                guardian_name: sheet.name.clone(),
                source,
                reason: format!("guardian character `{}` backend `{}` has unknown kind: {e}", sheet.name, backend.name),
            });
        }
    };
    let model_row = db
        .list_backend_models(char_model.backend_id)?
        .into_iter()
        .find(|m| m.model_id == char_model.model);
    let defaults = model_row.as_ref().map(|m| &m.tunables);
    let max_tokens = char_model.max_tokens.or_else(|| defaults.and_then(|d| d.max_tokens));
    let temperature = char_model.temperature.or_else(|| defaults.and_then(|d| d.temperature));
    let top_p = char_model.top_p.or_else(|| defaults.and_then(|d| d.top_p));
    let effort = char_model.effort.clone().or_else(|| defaults.and_then(|d| d.effort.clone()));
    let thinking_budget = char_model.thinking_budget.or_else(|| defaults.and_then(|d| d.thinking_budget));
    let thinking_style = char_model.thinking_style.clone().or_else(|| defaults.and_then(|d| d.thinking_style.clone()));
    Ok(GuardianLookup::Resolved(ResolvedGuardian {
        guardian_id,
        guardian_name: sheet.name,
        source,
        backend: backend.name,
        backend_kind,
        backend_url: backend.base_url,
        model: char_model.model,
        max_tokens: non_negative(max_tokens),
        tunables: SlotTunables {
            hosted: Vec::new(),
            max_tokens: None,
            temperature,
            top_p,
            effort,
            thinking_budget: non_negative(thinking_budget),
            thinking_style,
            verbosity: char_model.verbosity,
            reasoning_summary: char_model.reasoning_summary,
            replay_phase: char_model.replay_phase,
            decide: None,
        },
    }))
}

/// Resolve the guardian character for `context_id`, live:
/// 1. Explicit `contexts.guardian_id` on `context_id`
/// 2. Default `characters.guardian_id` on `context_id`'s performer
/// 3. Nearest `contexts.guardian_id` climbing `contexts.senpai_ctx`
pub fn resolve_guardian(db: &KernelDb, context_id: ContextId) -> KernelDbResult<GuardianLookup> {
    resolve_guardian_with_config(db, context_id, None)
}

/// Like [`resolve_guardian`], with an optional `gate.toml` fallback
/// `(guardian_character_name, section_header)` applied when no context,
/// performer, or supervisor binding is set.
pub fn resolve_guardian_with_config(
    db: &KernelDb,
    context_id: ContextId,
    config_fallback: Option<(&str, &str)>,
) -> KernelDbResult<GuardianLookup> {
    let Some(row) = db.get_context(context_id)? else {
        return Ok(GuardianLookup::None);
    };
    if let Some(gid) = db.get_context_guardian(context_id)? {
        return resolve_guardian_character(db, gid, GuardianSource::Context);
    }
    if let Some(performer_id) = row.performer
        && let Some(gid) = db.get_character_guardian(performer_id)?
    {
        return resolve_guardian_character(db, gid, GuardianSource::Performer(db.name_for(performer_id)));
    }
    let mut visited = std::collections::HashSet::from([context_id]);
    let mut cursor = row.supervisor_ctx;
    let mut self_matched_supervisor: Option<(String, GuardianSource)> = None;
    while let Some(supervisor_id) = cursor {
        if !visited.insert(supervisor_id) || visited.len() > 64 {
            break;
        }
        let Some(supervisor_row) = db.get_context(supervisor_id)? else { break };
        if let Some(gid) = db.get_context_guardian(supervisor_id)? {
            let label = supervisor_row.label.unwrap_or_else(|| supervisor_id.short());
            if row.performer != Some(gid) {
                return resolve_guardian_character(db, gid, GuardianSource::Supervisor(label));
            }
            if self_matched_supervisor.is_none() {
                self_matched_supervisor = Some((db.name_for(gid), GuardianSource::Supervisor(label)));
            }
        }
        cursor = supervisor_row.supervisor_ctx;
    }
    if let Some((gname, section)) = config_fallback {
        let source = GuardianSource::GateConfig(section.to_string());
        let Some(sheet) = db.get_character_by_name(gname)? else {
            return Ok(GuardianLookup::Misconfigured {
                guardian_name: gname.to_string(),
                source,
                reason: format!(
                    "no character named `{gname}` (named in gate.toml {section}); create it with \
                     `kj character create '{gname}' --rc guardian --model '<backend>/<model>'`"
                ),
            });
        };
        if row.performer == Some(sheet.principal_id) {
            return Ok(GuardianLookup::Misconfigured {
                guardian_name: sheet.name.clone(),
                source,
                reason: format!(
                    "guardian `{}` (from gate.toml {section}) is this context's own performer and cannot judge itself",
                    sheet.name
                ),
            });
        }
        return resolve_guardian_character(db, sheet.principal_id, source);
    }
    if let Some((guardian_name, source)) = self_matched_supervisor {
        return Ok(GuardianLookup::Misconfigured {
            guardian_name: guardian_name.clone(),
            source: source.clone(),
            reason: format!(
                "inherited guardian `{guardian_name}` (from {source}) is this context's own performer and cannot judge itself"
            ),
        });
    }
    Ok(GuardianLookup::None)
}
