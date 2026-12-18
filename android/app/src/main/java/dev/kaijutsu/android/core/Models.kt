package dev.kaijutsu.android.core

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

@Serializable
data class KeypairMaterial(
    @SerialName("private_key_openssh") val privateKeyOpenssh: String,
    @SerialName("public_key_openssh") val publicKeyOpenssh: String,
    val fingerprint: String,
)

@Serializable
data class MobileConnectConfig(
    val host: String,
    val port: Int = 2222,
    val username: String,
    @SerialName("private_key_openssh") val privateKeyOpenssh: String,
    @SerialName("known_hosts_path") val knownHostsPath: String? = null,
    @SerialName("cas_cache_dir") val casCacheDir: String? = null,
    @SerialName("pinned_fingerprint") val pinnedFingerprint: String? = null,
    val insecure: Boolean = false,
)

@Serializable
data class MobileAudioRef(
    val hash: String,
    val label: String,
)

@Serializable
data class MobileVisual(
    val kind: String,
    val hash: String? = null,
    val svg: String? = null,
    val source: String? = null,
    val title: String? = null,
    val summary: String? = null,
    val label: String? = null,
    @SerialName("tune_count") val tuneCount: Int = 1,
) {
    val displayTitle: String
        get() = summary ?: title ?: label ?: when (kind) {
            "cas_image" -> "Image"
            "svg" -> "SVG"
            "abc_score" -> "Score"
            else -> "Media"
        }
}

@Serializable
data class MobileSpan(
    val text: String,
    val bold: Boolean = false,
    val italic: Boolean = false,
    val strikethrough: Boolean = false,
    val code: Boolean = false,
    @SerialName("heading_level") val headingLevel: Int? = null,
    @SerialName("code_block") val codeBlock: Boolean = false,
    val table: Boolean = false,
)

@Serializable
data class MobileBlock(
    val id: String,
    val role: String,
    val kind: String,
    val status: String,
    val tone: String,
    val collapsed: Boolean,
    @SerialName("can_fold") val canFold: Boolean,
    @SerialName("fold_summary") val foldSummary: String? = null,
    val text: String,
    val spans: List<MobileSpan> = emptyList(),
    @SerialName("audio_clips") val audioClips: List<MobileAudioRef> = emptyList(),
    val visuals: List<MobileVisual> = emptyList(),
    @SerialName("input_source") val inputSource: String? = null,
    @SerialName("is_public_assistant_reply") val isPublicAssistantReply: Boolean = false,
    @SerialName("created_at_ms") val createdAtMs: Long = 0,
)

@Serializable
data class FreshReply(
    @SerialName("block_id") val blockId: String,
    val text: String,
)

@Serializable
data class MobileTranscriptSnapshot(
    @SerialName("context_id") val contextId: String,
    val blocks: List<MobileBlock> = emptyList(),
    @SerialName("fresh_public_replies") val freshPublicReplies: List<FreshReply> = emptyList(),
)

@Serializable
data class MobileContextSummary(
    @SerialName("context_id") val contextId: String,
    val label: String,
    val performer: String? = null,
    @SerialName("model_route") val modelRoute: String? = null,
    @SerialName("forked_from") val forkedFrom: String? = null,
    val running: Boolean = false,
    val errored: Boolean = false,
    val archived: Boolean = false,
    @SerialName("has_open_ask") val hasOpenAsk: Boolean = false,
    @SerialName("is_root_console") val isRootConsole: Boolean = false,
    @SerialName("performed_by_person") val performedByPerson: Boolean = false,
    @SerialName("context_used_pct") val contextUsedPct: Float? = null,
    @SerialName("last_activity_at_ms") val lastActivityAtMs: Long = 0,
    @SerialName("tail_preview") val tailPreview: String? = null,
    val rank: Int? = null,
)

@Serializable
data class MobileAskOffer(
    val review: Boolean = false,
    val always: Boolean = false,
    val remember: Boolean = false,
    val escalate: Boolean = false,
    @SerialName("take_over") val takeOver: Boolean = false,
)

@Serializable
data class MobileAskRow(
    @SerialName("request_id") val requestId: String,
    val status: String,
    @SerialName("is_open") val isOpen: Boolean,
    val origin: String,
    @SerialName("context_id") val contextId: String? = null,
    @SerialName("context_label") val contextLabel: String? = null,
    val performer: String? = null,
    val reviewer: String? = null,
    val description: String = "",
    val statements: List<String> = emptyList(),
    @SerialName("created_at_ms") val createdAtMs: Long = 0,
    @SerialName("decided_at_ms") val decidedAtMs: Long? = null,
    val offer: MobileAskOffer = MobileAskOffer(),
)

@Serializable
data class NotifyPayload(
    val v: Int,
    val kind: String,
    val category: String = "attention",
    @SerialName("context_id") val contextId: String,
    @SerialName("context_label") val contextLabel: String? = null,
    val sender: String,
    @SerialName("ref_id") val refId: String? = null,
    val title: String,
    val summary: String? = null,
    val priority: String = "default",
    @SerialName("ask_id") val askId: String? = null,
)

/**
 * Visible draft delivery phase ("Within earshot" invariants).
 * Mic always defaults to closed; silence settles a segment and NEVER sends.
 */
sealed interface DraftPhaseUi {
    data object Idle : DraftPhaseUi
    data class Listening(val captureId: Long, val elapsedSec: Int = 0) : DraftPhaseUi
    data class Transcribing(val captureId: Long) : DraftPhaseUi
    data object Draft : DraftPhaseUi
    data class Sending(val pendingId: String) : DraftPhaseUi
    data class Sent(val blockId: String) : DraftPhaseUi
    data class OutcomeUnknown(val pendingId: String, val reason: String) : DraftPhaseUi
    data class DestinationRotated(
        val oldContextId: String,
        val successorId: String?,
        val successorLabel: String?,
    ) : DraftPhaseUi
}
