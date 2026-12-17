package dev.kaijutsu.android.core

/**
 * Detected live successor for an archived/rotated context.
 */
data class RotatedSuccessor(
    val oldContextId: String,
    val oldLabel: String,
    val successorId: String,
    val successorLabel: String,
)

/**
 * Pure rotation-detection and startup-selection helpers matching TUI's
 * `refresh.rs` semantics (`kj context rotate` archives the predecessor and
 * transfers its label atomically to the live successor).
 */
object ContextRotation {

    /**
     * Find a live successor when [currentContextId] has transitioned to archived.
     *
     * Matching priority:
     * 1. Live context carrying the predecessor's last known live label
     *    ([previousLiveLabel] or the archived row's own non-hex label).
     * 2. Unambiguous single live context sharing the predecessor's non-blank
     *    [MobileContextSummary.performer] (handles unlabeled or renamed rotations
     *    without jumping to a sibling lane when a performer holds several).
     */
    fun findRotatedSuccessor(
        contexts: List<MobileContextSummary>,
        currentContextId: String?,
        previousLiveLabel: String? = null,
        previousPerformer: String? = null,
    ): RotatedSuccessor? {
        if (currentContextId.isNullOrBlank()) return null

        val old = contexts.firstOrNull { it.contextId == currentContextId }
        // Still live — nothing rotated.
        if (old != null && !old.archived) return null
        // Unknown context and no prior live metadata — don't guess.
        if (old == null && previousLiveLabel.isNullOrBlank() && previousPerformer.isNullOrBlank()) {
            return null
        }

        val liveCandidates = contexts.filter { !it.archived && it.contextId != currentContextId }
        if (liveCandidates.isEmpty()) return null

        val candidateLabels = buildList {
            previousLiveLabel?.trim()?.takeIf { it.isNotEmpty() }?.let { add(it) }
            val oldLabel = old?.label?.trim().orEmpty()
            // Skip synthetic short-hex fallback labels (first 8 chars of contextId).
            if (oldLabel.isNotEmpty() && !currentContextId.startsWith(oldLabel, ignoreCase = true)) {
                if (oldLabel !in this) add(oldLabel)
            }
        }

        val byLabel = candidateLabels.firstNotNullOfOrNull { label ->
            liveCandidates.firstOrNull { it.label == label }
        }

        val successor = byLabel ?: run {
            val performer = old?.performer?.takeIf { it.isNotBlank() }
                ?: previousPerformer?.takeIf { it.isNotBlank() }
            if (performer != null) {
                val matching = liveCandidates.filter { it.performer == performer }
                matching.singleOrNull()
            } else {
                null
            }
        } ?: return null

        val displayOldLabel = candidateLabels.firstOrNull()
            ?: old?.label?.takeIf { it.isNotBlank() }
            ?: currentContextId.take(8)

        return RotatedSuccessor(
            oldContextId = currentContextId,
            oldLabel = displayOldLabel,
            successorId = successor.contextId,
            successorLabel = successor.label.ifBlank { successor.contextId.take(8) },
        )
    }

    /**
     * Pick the initial context on cold start:
     * 1. [savedContextId] if still live.
     * 2. Live rotated successor of [savedContextId] if it rotated while closed.
     * 3. Live root console (`console`).
     * 4. First live context.
     */
    fun resolveInitialContext(
        contexts: List<MobileContextSummary>,
        savedContextId: String?,
        savedContextLabel: String? = null,
    ): MobileContextSummary? {
        if (!savedContextId.isNullOrBlank()) {
            contexts.firstOrNull { !it.archived && it.contextId == savedContextId }?.let { return it }
            val rotated = findRotatedSuccessor(
                contexts = contexts,
                currentContextId = savedContextId,
                previousLiveLabel = savedContextLabel,
            )
            if (rotated != null) {
                contexts.firstOrNull { !it.archived && it.contextId == rotated.successorId }?.let { return it }
            }
        }
        return contexts.firstOrNull { !it.archived && it.isRootConsole }
            ?: contexts.firstOrNull { !it.archived }
    }
}
