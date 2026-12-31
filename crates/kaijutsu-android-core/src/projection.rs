//! Mobile presentation projections over `kaijutsu-present` and `kaijutsu-client`.
//!
//! Pure, serializable view models sent across the Rust → Kotlin seam:
//! - [`MobileBlock`]: formatted block text, semantic tone, fold state, and
//!   whether the block is a public assistant reply eligible for TTS.
//! - [`FreshReplyTracker`]: enforces the invariant that Android TTS speaks ONLY
//!   fresh settled public assistant responses (`BlockKind::Text`, `Role::Model`)
//!   — never old history on attach/reconnect, tool chatter, thinking, or drifts.
//! - [`MobileContextSummary`]: ranked context row with lineage, activity, fill %,
//!   and ask flags for the Contexts tab and quick switcher.
//! - [`MobileAskRow`]: open or historical ask with shared [`Offer`] flags.

use std::collections::{HashMap, HashSet};

use kaijutsu_client::{ContextInfo, ranked_seats};
use kaijutsu_present::asks::Offer;
use kaijutsu_present::context::{active, model_route};
use kaijutsu_present::fold::{AutoFold, collapses_by_default, has_fold};
use kaijutsu_present::format::{BlockTone, block_tone, fold_line, format_single_block};
use kaijutsu_present::markdown::{parse_to_rich_spans, should_render_markdown};
use kaijutsu_types::{
    AskDetail, AskSummary, BlockId, BlockKind, BlockSnapshot, ContentType, ContextId, PrincipalId,
    Role, Status,
};
use serde::{Deserialize, Serialize};

/// Semantic color/style tone mapped from [`kaijutsu_present::format::BlockTone`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileBlockTone {
    User,
    Assistant,
    Thinking,
    ToolCall,
    ToolResult,
    ToolError,
    ErrorWarning,
    ErrorSeverity,
    ErrorFatal,
    DriftPush,
    DriftPull,
    DriftMerge,
    Notification,
    Resource,
    Foreground,
    Dim,
}

impl From<BlockTone> for MobileBlockTone {
    fn from(tone: BlockTone) -> Self {
        match tone {
            BlockTone::User => Self::User,
            BlockTone::Assistant => Self::Assistant,
            BlockTone::Thinking => Self::Thinking,
            BlockTone::ToolCall => Self::ToolCall,
            BlockTone::ToolResult => Self::ToolResult,
            BlockTone::ToolError => Self::ToolError,
            BlockTone::ErrorWarning => Self::ErrorWarning,
            BlockTone::ErrorSeverity => Self::ErrorSeverity,
            BlockTone::ErrorFatal => Self::ErrorFatal,
            BlockTone::DriftPush => Self::DriftPush,
            BlockTone::DriftPull => Self::DriftPull,
            BlockTone::DriftMerge => Self::DriftMerge,
            BlockTone::Notification => Self::Notification,
            BlockTone::Resource => Self::Resource,
            BlockTone::Foreground => Self::Foreground,
            BlockTone::Dim => Self::Dim,
        }
    }
}

/// One styled markdown span projected from `kaijutsu-present::markdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileSpan {
    pub text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strikethrough: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub code: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading_level: Option<u8>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub code_block: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub table: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Playable CAS audio reference extracted from a transcript block (e.g. from
/// `kj audio render`, `kj play --cas`, or an inline `Clip` JSON record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAudioRef {
    pub hash: String,
    pub label: String,
}

/// Visual media attachment extracted from a transcript block for inline Android
/// rendering (and tap-to-zoom fullscreen view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MobileVisual {
    /// Raster image stored in kernel CAS (`ContentType::Media`, 32-hex hash).
    CasImage { hash: String, label: String },
    /// Self-contained SVG document (`ContentType::Svg`, ```` ```svg ```` fence, or inline `<svg>`).
    Svg { svg: String, label: String },
    /// ABC sheet music (`ContentType::Abc`, ```` ```abc ```` fence, or bare `X:` + `K:`).
    AbcScore {
        source: String,
        title: String,
        summary: String,
        tune_count: usize,
    },
}

/// One projected block for the Android transcript list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileBlock {
    pub id: String,
    pub role: String,
    pub kind: String,
    pub status: String,
    pub tone: MobileBlockTone,
    pub collapsed: bool,
    pub can_fold: bool,
    /// Compact one-line summary shown on a folded chip (e.g. `thinking · 12 lines · ...`).
    pub fold_summary: Option<String>,
    /// Full formatted text rendered when expanded (or in the detail sheet).
    pub text: String,
    /// Styled markdown spans from `kaijutsu-present::markdown` when the block
    /// is markdown (`should_render_markdown`); empty for plain/tool blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<MobileSpan>,
    /// Playable CAS audio references found in this block (tap-to-play chips).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_clips: Vec<MobileAudioRef>,
    /// Inline visual attachments (CAS images, SVGs, and ABC sheet music).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visuals: Vec<MobileVisual>,
    /// Optional input origin/modality (e.g. `"android-speech"` for dictated prompts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_source: Option<String>,
    /// True only for `Role::Model` + `BlockKind::Text` (public assistant prose).
    pub is_public_assistant_reply: bool,
    pub created_at_ms: u64,
}

/// Per-context fold state and transcript projection.
#[derive(Default)]
pub struct MobileTranscriptProjector {
    collapsed: HashMap<BlockId, bool>,
    folds: AutoFold,
}

impl MobileTranscriptProjector {
    pub fn toggle_fold(&mut self, block_id: BlockId, blocks: &[BlockSnapshot]) -> bool {
        let Some(block) = blocks.iter().find(|b| b.id == block_id) else {
            return false;
        };
        let currently_collapsed = self.is_collapsed(block);
        self.collapsed.insert(block_id, !currently_collapsed);
        self.folds.decide(block_id);
        true
    }

    pub fn project(&mut self, context_id: ContextId, blocks: &[BlockSnapshot]) -> Vec<MobileBlock> {
        self.project_with_audio_classifier(context_id, blocks, |_| false)
    }

    /// Project transcript blocks while classifying `ContentType::Media` CAS
    /// hashes that are already known to be audio (e.g. recorded clips or
    /// cached WAV/OGG blobs) as playable audio chips instead of raster images.
    pub fn project_with_audio_classifier(
        &mut self,
        context_id: ContextId,
        blocks: &[BlockSnapshot],
        is_audio_hash: impl Fn(&str) -> bool,
    ) -> Vec<MobileBlock> {
        for block in blocks {
            self.collapsed
                .entry(block.id)
                .or_insert_with(|| block.collapsed || collapses_by_default(block.kind));
        }
        for id in self.folds.sweep(blocks, None) {
            self.collapsed.insert(id, true);
        }
        let live: HashSet<BlockId> = blocks.iter().map(|b| b.id).collect();
        self.folds.retain(&live);

        let by_id: HashMap<BlockId, &BlockSnapshot> = blocks.iter().map(|b| (b.id, b)).collect();
        let resolve = |id: &BlockId| by_id.get(id).copied().cloned();

        blocks
            .iter()
            .filter(|b| b.status != Status::Draft && !b.excluded)
            .map(|block| {
                let folded = self.is_collapsed(block);
                let mut view_block = block.clone();
                view_block.collapsed = folded;
                let text = format_single_block(&view_block, Some(context_id), &resolve);
                let fold_summary = if has_fold(block, folded) {
                    fold_line(block).or_else(|| first_line_preview(&text))
                } else {
                    None
                };
                let spans = if !folded && should_render_markdown(block) {
                    parse_to_rich_spans(&text)
                        .into_iter()
                        .map(|s| MobileSpan {
                            text: s.text,
                            bold: s.bold,
                            italic: s.italic,
                            strikethrough: s.strikethrough,
                            code: s.code,
                            heading_level: s.heading_level,
                            code_block: s.code_block,
                            table: s.table,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let mut audio_clips = extract_audio_refs(block);
                let mut visuals = extract_visuals(block);
                if block.content_type == ContentType::Media
                    && let Ok(hash) = kaijutsu_cas::ContentHash::from_str_checked(block.content.trim())
                {
                    let h = hash.into_inner();
                    if is_audio_hash(&h) {
                        visuals.retain(|v| !matches!(v, MobileVisual::CasImage { hash: vh, .. } if vh == &h));
                        if !audio_clips.iter().any(|c| c.hash == h) {
                            audio_clips.push(MobileAudioRef {
                                label: format!("Audio clip · {}", &h[..8]),
                                hash: h,
                            });
                        }
                    }
                }
                MobileBlock {
                    id: block.id.to_key(),
                    role: role_label(block.role).to_string(),
                    kind: block.kind.as_str().to_string(),
                    status: status_label(block.status).to_string(),
                    tone: block_tone(block).into(),
                    collapsed: folded,
                    can_fold: has_fold(block, folded),
                    fold_summary,
                    text,
                    spans,
                    audio_clips,
                    visuals,
                    input_source: block.input_source.clone(),
                    is_public_assistant_reply: is_public_assistant_block(block),
                    created_at_ms: block.created_at,
                }
            })
            .collect()
    }

    fn is_collapsed(&self, block: &BlockSnapshot) -> bool {
        self.collapsed
            .get(&block.id)
            .copied()
            .unwrap_or_else(|| block.collapsed || collapses_by_default(block.kind))
    }
}

/// Extract playable CAS audio references from a block so Android can render
/// tap-to-play chips without guessing over arbitrary git/build hashes.
///
/// Matches:
/// 1. Inline `kaijutsu_audio::Clip` JSON records (`"media"` + `"mime": "audio/..."`).
/// 2. `kj audio render` output (`<64-hex>\n<seconds> s, <rate> Hz, <bytes> bytes...`).
/// 3. `kj play --cas` / audio-context lines carrying a 64-hex BLAKE3 hash alongside
///    `audio/wav`, `audio/ogg`, or `cas:` with audio context.
pub fn extract_audio_refs(block: &BlockSnapshot) -> Vec<MobileAudioRef> {
    let mut out: Vec<MobileAudioRef> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |hash: String, label: String| {
        let lower = hash.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            out.push(MobileAudioRef { hash: lower, label });
        }
    };

    let raw = block.content.trim();
    if raw.starts_with('{')
        && let Ok(clip) = kaijutsu_audio::Clip::parse(raw)
        && clip.mime.starts_with("audio/")
    {
        let h = clip.media.to_string();
        let label = format!("Clip · {}", &h[..8]);
        push(h, label);
    }

    let lines: Vec<&str> = raw.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        // `kj audio render` emits:
        //   <32-hex-hash>
        //   2.40 s, 16000 Hz, 76844 bytes, 1 source(s)
        if is_cas_hash(trimmed)
            && let Some(next) = lines.get(idx + 1).map(|l| l.trim())
            && next.contains(" Hz")
            && next.contains(" bytes")
        {
            let dur = next.split(',').next().unwrap_or("").trim();
            let label = if !dur.is_empty() {
                format!("Audio · {dur}")
            } else {
                format!("Audio · {}", &trimmed[..8])
            };
            push(trimmed.to_string(), label);
            continue;
        }

        // `kj play --cas <hash>` output or prose citing `audio/wav` / `audio/ogg` with a CAS hash.
        let lower_line = trimmed.to_ascii_lowercase();
        if lower_line.contains("audio/wav") || lower_line.contains("audio/ogg") {
            for token in trimmed.split(|c: char| !c.is_ascii_hexdigit()) {
                if is_cas_hash(token) {
                    push(token.to_string(), format!("Audio · {}", &token[..8]));
                }
            }
        }
    }

    out
}

fn is_cas_hash(s: &str) -> bool {
    kaijutsu_cas::ContentHash::from_str_checked(s).is_ok()
}

/// Extract inline visual attachments (CAS images, SVGs, and ABC sheet music)
/// from a block snapshot. Mirrors `kaijutsu-app/src/text/rich.rs` and
/// `kaijutsu-tui/src/score.rs` detection rules.
pub fn extract_visuals(block: &BlockSnapshot) -> Vec<MobileVisual> {
    let mut visuals = Vec::new();
    let raw = block.content.trim();
    if raw.is_empty() {
        return visuals;
    }

    // 1. Authoritative ContentType::Media (raster image in CAS, 32-hex hash).
    if block.content_type == ContentType::Media {
        if let Ok(hash) = kaijutsu_cas::ContentHash::from_str_checked(raw) {
            let h = hash.into_inner();
            let label = format!("Image · {}", &h[..8]);
            visuals.push(MobileVisual::CasImage { hash: h, label });
        }
        return visuals;
    }

    // 2. Authoritative ContentType::Svg or inline/fenced <svg>...</svg>.
    if block.content_type == ContentType::Svg {
        if let Some(svg) = extract_svg_fragment(raw) {
            visuals.push(MobileVisual::Svg {
                svg,
                label: "SVG".into(),
            });
        }
        return visuals;
    }

    // 3. Authoritative ContentType::Abc.
    if block.content_type == ContentType::Abc {
        if let Some(score) = build_abc_visual(raw) {
            visuals.push(score);
        }
        return visuals;
    }

    // 4. Sniffed visuals inside Markdown/Plain blocks (fenced ```svg / ```abc,
    //    bare `<svg>...</svg>`, or bare ABC with `X:` + `K:` in Plain).
    if let Some(svg) = extract_fenced_lang(raw, &["svg"])
        .and_then(|inner| extract_svg_fragment(&inner))
        .or_else(|| extract_svg_fragment(raw))
    {
        visuals.push(MobileVisual::Svg {
            svg,
            label: "SVG".into(),
        });
    }

    let abc_source = match block.content_type {
        ContentType::Markdown => extract_fenced_lang(raw, &["abc", "abc-notation"]),
        ContentType::Plain => extract_fenced_lang(raw, &["abc", "abc-notation"])
            .or_else(|| looks_like_bare_abc(raw).then(|| raw.to_string())),
        _ => None,
    };
    if let Some(src) = abc_source
        && let Some(score) = build_abc_visual(&src)
    {
        visuals.push(score);
    }

    visuals
}

fn extract_svg_fragment(text: &str) -> Option<String> {
    let start = text.find("<svg")?;
    let end_rel = text[start..].rfind("</svg>")?;
    let end = start + end_rel + "</svg>".len();
    Some(text[start..end].to_string())
}

fn extract_fenced_lang(text: &str, langs: &[&str]) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut start = None;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim().to_ascii_lowercase();
            if langs.iter().any(|l| *l == lang) {
                start = Some(idx);
                break;
            }
        }
    }
    let start = start?;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.trim().starts_with("```"))?
        .0;
    let inner = lines[start + 1..end].join("\n").trim().to_string();
    (!inner.is_empty()).then_some(inner)
}

fn looks_like_bare_abc(text: &str) -> bool {
    let mut has_x = false;
    let mut has_k = false;
    for line in text.lines().take(32) {
        let t = line.trim_start();
        if t.starts_with("X:") && t[2..].trim().chars().next().is_some_and(|c| c.is_ascii_digit()) {
            has_x = true;
        } else if t.starts_with("K:") && !t[2..].trim().is_empty() {
            has_k = true;
        }
        if has_x && has_k {
            return true;
        }
    }
    false
}

fn raw_abc_header(raw: &str, prefix: &str) -> Option<String> {
    raw.lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix(prefix).map(|v| v.trim().to_string()))
        .filter(|v| !v.is_empty())
}

fn build_abc_visual(source: &str) -> Option<MobileVisual> {
    let parsed = kaijutsu_abc::parse(source);
    let first = parsed.value.first()?;
    let title = first
        .header
        .titles
        .first()
        .cloned()
        .filter(|t| !t.trim().is_empty())
        .or_else(|| raw_abc_header(source, "T:"))
        .unwrap_or_else(|| "Score".to_string());
    let key = raw_abc_header(source, "K:").unwrap_or_else(|| "C".to_string());
    let meter = raw_abc_header(source, "M:").unwrap_or_else(|| "4/4".to_string());
    let tempo = raw_abc_header(source, "Q:");
    let voices = first.voices.len().max(1);

    let mut summary = format!("♪ {title} · K:{key} · M:{meter}");
    if let Some(q) = tempo {
        summary.push_str(&format!(" · Q:{q}"));
    }
    if voices > 1 {
        summary.push_str(&format!(" · {voices}v"));
    }
    Some(MobileVisual::AbcScore {
        source: source.to_string(),
        title,
        summary,
        tune_count: parsed.value.len(),
    })
}

/// Whether `block` is a public assistant reply eligible to be spoken aloud.
pub fn is_public_assistant_block(block: &BlockSnapshot) -> bool {
    block.role == Role::Model
        && block.kind == BlockKind::Text
        && !block.excluded
        && !block.content.trim().is_empty()
}

/// Tracks which assistant blocks existed at attach/reconnect so Android TTS
/// only ever speaks *fresh* settled public responses.
#[derive(Debug, Default)]
pub struct FreshReplyTracker {
    seen_or_spoken: HashSet<BlockId>,
    hydrated: bool,
}

impl FreshReplyTracker {
    /// Whether this tracker has already recorded its attach/reconnect baseline.
    pub fn is_hydrated(&self) -> bool {
        self.hydrated
    }

    /// Seed the baseline on attach or reconnect. Running or waiting public
    /// assistant replies can still speak once they settle to `Done`; do not
    /// mark them seen until then.
    pub fn seed_baseline(&mut self, blocks: &[BlockSnapshot]) {
        for block in blocks {
            if block.role == Role::Model
                && block.kind == BlockKind::Text
                && !block.excluded
                && matches!(block.status, Status::Running | Status::Waiting)
            {
                continue;
            }
            self.seen_or_spoken.insert(block.id);
        }
        self.hydrated = true;
    }

    /// Inspect current blocks and return any newly settled public assistant
    /// replies (`Status::Done`) that arrived after baseline seeding.
    pub fn drain_fresh_replies(&mut self, blocks: &[BlockSnapshot]) -> Vec<(String, String)> {
        if !self.hydrated {
            return Vec::new();
        }
        let mut fresh = Vec::new();
        for block in blocks {
            if !is_public_assistant_block(block) || block.status != Status::Done {
                continue;
            }
            if self.seen_or_spoken.insert(block.id) {
                fresh.push((block.id.to_key(), block.content.trim().to_string()));
            }
        }
        fresh
    }
}

/// Context summary row for the Contexts tab, quick switcher, and tree view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MobileContextSummary {
    pub context_id: String,
    pub label: String,
    pub performer: Option<String>,
    pub model_route: Option<String>,
    pub forked_from: Option<String>,
    pub running: bool,
    pub errored: bool,
    pub archived: bool,
    pub has_open_ask: bool,
    pub is_root_console: bool,
    pub performed_by_person: bool,
    pub context_used_pct: Option<f32>,
    pub last_activity_at_ms: u64,
    pub tail_preview: Option<String>,
    /// Rank position among live contexts (`None` when archived or unranked).
    pub rank: Option<usize>,
}

/// Project `list_contexts` into mobile summaries ordered by `kaijutsu_client::rank`.
pub fn project_contexts(
    contexts: &[ContextInfo],
    open_ask_contexts: &HashSet<ContextId>,
) -> Vec<MobileContextSummary> {
    let ranked = ranked_seats(contexts);
    let rank_by_id: HashMap<ContextId, usize> = ranked
        .iter()
        .enumerate()
        .map(|(idx, seat)| (seat.context_id, idx))
        .collect();

    let mut rows: Vec<MobileContextSummary> = contexts
        .iter()
        .map(|info| {
            let label = if info.label.is_empty() {
                info.id.short()
            } else {
                info.label.clone()
            };
            let route = model_route(&info.provider, &info.model, None);
            MobileContextSummary {
                context_id: info.id.to_string(),
                label,
                performer: info.performer.clone(),
                model_route: route,
                forked_from: info.forked_from.map(|id| id.to_string()),
                running: active(info.live_status, &info.hud),
                errored: info.live_status == Status::Error,
                archived: info.archived,
                has_open_ask: open_ask_contexts.contains(&info.id),
                is_root_console: info.is_root_console,
                performed_by_person: info.performed_by_person,
                context_used_pct: info.context_used_pct,
                last_activity_at_ms: info.last_activity_at.unwrap_or(info.created_at),
                tail_preview: info.top_block_preview.clone(),
                rank: rank_by_id.get(&info.id).copied(),
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        a.archived
            .cmp(&b.archived)
            .then_with(|| a.rank.unwrap_or(usize::MAX).cmp(&b.rank.unwrap_or(usize::MAX)))
            .then_with(|| b.last_activity_at_ms.cmp(&a.last_activity_at_ms))
    });
    rows
}

/// Serializable mirror of [`kaijutsu_present::asks::Offer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAskOffer {
    pub review: bool,
    pub always: bool,
    pub remember: bool,
    pub escalate: bool,
    pub take_over: bool,
}

impl From<Offer> for MobileAskOffer {
    fn from(o: Offer) -> Self {
        Self {
            review: o.review,
            always: o.always,
            remember: o.remember,
            escalate: o.escalate,
            take_over: o.take_over,
        }
    }
}

/// One row for the Android Ledger tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAskRow {
    pub request_id: String,
    pub status: String,
    pub is_open: bool,
    pub origin: String,
    pub context_id: Option<String>,
    pub context_label: Option<String>,
    pub performer: Option<String>,
    pub reviewer: Option<String>,
    pub description: String,
    pub statements: Vec<String>,
    pub created_at_ms: i64,
    pub decided_at_ms: Option<i64>,
    pub offer: MobileAskOffer,
}

pub fn project_ask_summary(
    summary: &AskSummary,
    me: Option<PrincipalId>,
    context_labels: &HashMap<ContextId, String>,
) -> MobileAskRow {
    MobileAskRow {
        request_id: summary.request_id.clone(),
        status: summary.status.as_str().to_string(),
        is_open: summary.status.is_open(),
        origin: summary.origin.as_str().to_string(),
        context_id: summary.context_id.map(|id| id.to_string()),
        context_label: summary
            .context_id
            .and_then(|id| context_labels.get(&id).cloned()),
        performer: summary.performer.as_ref().map(|p| p.name.clone()),
        reviewer: summary.reviewer.as_ref().map(|p| p.name.clone()),
        description: summary.description.clone(),
        statements: summary.statements.clone(),
        created_at_ms: summary.created_at_ms,
        decided_at_ms: summary.decided_at_ms,
        offer: Offer::of(summary, me).into(),
    }
}

/// Detailed ask payload for the in-app Ledger detail sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAskDetail {
    pub row: MobileAskRow,
    pub tool: Option<String>,
    pub exec_source: Option<String>,
    pub cwd: Option<String>,
    pub decision_option: Option<String>,
    pub decision_reason: Option<String>,
    pub decision_by: Option<String>,
}

pub fn project_ask_detail(
    detail: &AskDetail,
    me: Option<PrincipalId>,
    context_labels: &HashMap<ContextId, String>,
) -> MobileAskDetail {
    MobileAskDetail {
        row: project_ask_summary(&detail.summary, me, context_labels),
        tool: detail.tool.clone(),
        exec_source: detail.exec_source.clone(),
        cwd: detail.cwd.clone(),
        decision_option: detail.decision.as_ref().and_then(|d| d.option.clone()),
        decision_reason: detail.decision.as_ref().and_then(|d| d.auto_reason.clone()),
        decision_by: detail
            .decision
            .as_ref()
            .and_then(|d| d.decided_by.as_ref().map(|p| p.name.clone())),
    }
}

fn first_line_preview(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect())
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Model => "model",
        Role::System => "system",
        Role::Tool => "tool",
        Role::Asset => "asset",
    }
}

fn status_label(status: Status) -> &'static str {
    match status {
        Status::Pending => "pending",
        Status::Running => "running",
        Status::Done => "done",
        Status::Error => "error",
        Status::Draft => "draft",
        Status::Waiting => "waiting",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_block(
        ctx: ContextId,
        seq: u64,
        role: Role,
        kind: BlockKind,
        status: Status,
        text: &str,
    ) -> BlockSnapshot {
        let mut b = BlockSnapshot::text(
            BlockId::new(ctx, PrincipalId::new(), seq),
            None,
            role,
            text,
        );
        b.kind = kind;
        b.status = status;
        b
    }

    #[test]
    fn fresh_reply_tracker_never_speaks_history_thinking_or_tools() {
        let ctx = ContextId::new();
        let old_reply = mk_block(ctx, 1, Role::Model, BlockKind::Text, Status::Done, "Old history");
        let thinking = mk_block(ctx, 2, Role::Model, BlockKind::Thinking, Status::Done, "hmm");
        let tool = mk_block(ctx, 3, Role::Model, BlockKind::ToolCall, Status::Done, "cargo test");
        let streaming = mk_block(ctx, 4, Role::Model, BlockKind::Text, Status::Running, "Half");

        let mut tracker = FreshReplyTracker::default();
        tracker.seed_baseline(&[old_reply.clone()]);

        // History, thinking, tool calls, and still-streaming text produce nothing.
        let out = tracker.drain_fresh_replies(&[
            old_reply.clone(),
            thinking.clone(),
            tool.clone(),
            streaming.clone(),
        ]);
        assert!(out.is_empty(), "expected no spoken replies yet, got {out:?}");

        // Once the streaming reply settles to Done, it fires exactly once.
        let mut settled = streaming;
        settled.status = Status::Done;
        settled.content = "Try it once without the bass.".into();
        let out = tracker.drain_fresh_replies(&[old_reply.clone(), thinking, tool, settled.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "Try it once without the bass.");

        // Second poll does not repeat the spoken reply.
        assert!(tracker.drain_fresh_replies(&[old_reply, settled]).is_empty());
    }

    #[test]
    fn fresh_reply_tracker_speaks_running_reply_after_mid_turn_reconnect() {
        let ctx = ContextId::new();
        let old_reply = mk_block(ctx, 1, Role::Model, BlockKind::Text, Status::Done, "Already said");
        let in_flight = mk_block(ctx, 2, Role::Model, BlockKind::Text, Status::Running, "Partial");

        let mut tracker = FreshReplyTracker::default();
        tracker.seed_baseline(&[old_reply.clone(), in_flight.clone()]);

        // Neither settled history nor still-streaming text speaks immediately.
        assert!(tracker.drain_fresh_replies(&[old_reply.clone(), in_flight.clone()]).is_empty());

        // When the in-flight reply completes after reconnect, it speaks once.
        let mut completed = in_flight;
        completed.status = Status::Done;
        completed.content = "Done after reconnect.".into();
        let out = tracker.drain_fresh_replies(&[old_reply.clone(), completed.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "Done after reconnect.");

        assert!(tracker.drain_fresh_replies(&[old_reply, completed]).is_empty());
    }

    #[test]
    fn fresh_reply_tracker_speaks_waiting_reply_once_after_reconnect() {
        let ctx = ContextId::new();
        let history = mk_block(ctx, 1, Role::Model, BlockKind::Text, Status::Done, "Earlier reply.");
        let mut waiting = mk_block(ctx, 2, Role::Model, BlockKind::Text, Status::Waiting, "Partial reply.");
        let mut tool = mk_block(ctx, 3, Role::Model, BlockKind::ToolCall, Status::Waiting, "Pending tool.");

        let mut tracker = FreshReplyTracker::default();
        tracker.seed_baseline(std::slice::from_ref(&history));
        tracker.seed_baseline(&[history.clone(), waiting.clone(), tool.clone()]);
        assert!(tracker.drain_fresh_replies(&[history.clone(), waiting.clone(), tool.clone()]).is_empty());

        waiting.status = Status::Done;
        waiting.content = "Finished after reconnect.".into();
        tool.status = Status::Done;
        let blocks = [history, waiting, tool];
        assert_eq!(tracker.drain_fresh_replies(&blocks),
            vec![(blocks[1].id.to_key(), "Finished after reconnect.".to_string())]);
        assert!(tracker.drain_fresh_replies(&blocks).is_empty());
    }

    #[test]
    fn extract_audio_refs_detects_render_play_and_clip_blocks_only() {
        let ctx = ContextId::new();
        let hash = "0123456789abcdef0123456789abcdef";

        // `kj audio render` output
        let render_block = mk_block(
            ctx,
            1,
            Role::Tool,
            BlockKind::ToolResult,
            Status::Done,
            &format!("{hash}\n2.40 s, 16000 Hz, 76844 bytes, 1 source(s)"),
        );
        let refs = extract_audio_refs(&render_block);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].hash, hash);
        assert_eq!(refs[0].label, "Audio · 2.40 s");

        // `kj play --cas` output
        let play_block = mk_block(
            ctx,
            2,
            Role::Tool,
            BlockKind::ToolResult,
            Status::Done,
            &format!("playing cas:{hash} (audio/wav) — 2 listener(s)"),
        );
        let refs = extract_audio_refs(&play_block);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].hash, hash);

        // Plain unrelated 32-hex hash must NOT produce a false Play chip.
        let sha_block = mk_block(
            ctx,
            3,
            Role::Tool,
            BlockKind::ToolResult,
            Status::Done,
            &format!("md5: {hash}  target/release/kaijutsu-mcp"),
        );
        assert!(extract_audio_refs(&sha_block).is_empty());
    }

    #[test]
    fn shipped_jam_guides_only_project_a_score_when_a_take_is_published() {
        let ctx = ContextId::new();
        let seed = |slug: &str| {
            kaijutsu_kernel::seed_skills::seed_body(&format!("/config/skills/{slug}/SKILL.md"))
                .unwrap_or_else(|| panic!("missing shipped skill: {slug}"))
        };
        let mut projector = MobileTranscriptProjector::default();
        let mut seq = 0;
        for slug in ["house-band", "second-knock", "pass-eight"] {
            for content_type in [ContentType::Markdown, ContentType::Plain] {
                seq += 1;
                let mut block =
                    mk_block(ctx, seq, Role::Tool, BlockKind::ToolResult, Status::Done, seed(slug));
                block.content_type = content_type;
                let projected = projector.project(ctx, std::slice::from_ref(&block));
                assert!(
                    !projected[0].visuals.iter().any(|visual| matches!(visual, MobileVisual::AbcScore { .. })),
                    "{slug} ({content_type:?}) became an ABC visual",
                );
            }
        }

        let mut takes = Vec::new();
        for block in seed("second-knock").split("\n```text\n").skip(1).filter(|s| s.trim_start().starts_with("X:")) {
            let (abc, _) = block.split_once("\n```").expect("closing score fence");
            let published = format!("```abc\n{abc}\n```\n");
            seq += 1;
            let mut block = mk_block(ctx, seq, Role::Model, BlockKind::Text, Status::Done, &published);
            block.content_type = ContentType::Markdown;
            takes.push(block);
        }
        assert_eq!(takes.len(), 2);
        let projected = projector.project(ctx, &takes);
        assert_eq!(projected.len(), 2, "both published takes project as separate messages");
        let mut titles = Vec::new();
        for (view, take) in projected.iter().zip(&takes) {
            assert_eq!(view.id, take.id.to_key());
            let [MobileVisual::AbcScore { source, title, tune_count: 1, .. }] = view.visuals.as_slice() else {
                panic!("second-knock take did not project as one ABC tune");
            };
            assert!(!title.is_empty() && title != "Score", "second-knock take needs a title");
            assert_eq!(kaijutsu_abc::parse(source).value[0].voices.len(), 2);
            titles.push(title.clone());
        }
        assert_ne!(titles[0], titles[1], "second-knock takes need distinct titles");
    }

    #[test]
    fn extract_visuals_detects_cas_image_svg_and_abc() {
        let ctx = ContextId::new();
        let hash = "abcdef0123456789abcdef0123456789";

        // 1. CAS raster image block (`ContentType::Media`)
        let mut img = mk_block(ctx, 1, Role::Asset, BlockKind::Text, Status::Done, hash);
        img.content_type = ContentType::Media;
        assert_eq!(
            extract_visuals(&img),
            vec![MobileVisual::CasImage {
                hash: hash.into(),
                label: "Image · abcdef01".into(),
            }]
        );

        // 2. Inline SVG block (`ContentType::Svg`)
        let svg_doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="15"/></svg>"#;
        let mut svg_block = mk_block(ctx, 2, Role::Model, BlockKind::Text, Status::Done, svg_doc);
        svg_block.content_type = ContentType::Svg;
        assert_eq!(
            extract_visuals(&svg_block),
            vec![MobileVisual::Svg {
                svg: svg_doc.into(),
                label: "SVG".into(),
            }]
        );

        // 3. Fenced ```abc inside Markdown block
        let md = "Try this motif:\n\n```abc\nX:1\nT:Piano Sketch\nM:3/4\nK:Dm\nDEF|GFE|\n```\n";
        let mut md_block = mk_block(ctx, 3, Role::Model, BlockKind::Text, Status::Done, md);
        md_block.content_type = ContentType::Markdown;
        let visuals = extract_visuals(&md_block);
        assert_eq!(visuals.len(), 1);
        match &visuals[0] {
            MobileVisual::AbcScore {
                title,
                summary,
                tune_count,
                ..
            } => {
                assert_eq!(title, "Piano Sketch");
                assert!(summary.contains("K:Dm") && summary.contains("M:3/4"), "summary={summary}");
                assert_eq!(*tune_count, 1);
            }
            other => panic!("expected AbcScore, got {other:?}"),
        }
    }
}
