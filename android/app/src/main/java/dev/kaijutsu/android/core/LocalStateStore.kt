package dev.kaijutsu.android.core

import android.content.SharedPreferences
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import java.io.File

/**
 * Per-context transcript scroll position anchored by stable kernel [blockId]
 * (not fragile list index) so returning to Chat, rotating, or reopening the
 * app snaps directly to where the person was reading without scrolling through
 * the entire history.
 */
@Serializable
data class ChatScrollAnchor(
    val blockId: String? = null,
    val offsetPx: Int = 0,
    val atBottom: Boolean = true,
)

/**
 * Per-context Music Stand reading state persisted across tab switches,
 * backgrounding, network blips, and cold restarts so active sheet music and
 * page number stay rock-solid even in airplane mode.
 */
@Serializable
data class StandReadingState(
    val pinnedChartKey: String? = null,
    val selectedVoiceId: String? = null,
    val currentPage: Int = 0,
    val pageTurnMode: Boolean = true,
    val subMode: String = "music",
)

/** Pure, JVM-testable position math shared by Chat and Stand Mode. */
object ReadingPositionMath {
    /**
     * Resolve `(itemIndex, scrollOffsetPx)` to snap directly to when entering a
     * context or restoring from cache. Returns `null` when [blocks] is empty.
     */
    fun resolveChatScrollTarget(
        blocks: List<MobileBlock>,
        anchor: ChatScrollAnchor?,
    ): Pair<Int, Int>? {
        if (blocks.isEmpty()) return null
        if (anchor == null || anchor.atBottom) {
            return blocks.lastIndex to 0
        }
        val targetId = anchor.blockId
        if (!targetId.isNullOrBlank()) {
            val idx = blocks.indexOfFirst { it.id == targetId }
            if (idx >= 0) {
                return idx to anchor.offsetPx.coerceAtLeast(0)
            }
        }
        return blocks.lastIndex to 0
    }

    /** True when the viewport is already at or within one item of the tail. */
    fun isNearBottom(lastVisibleIndex: Int?, totalCount: Int): Boolean {
        if (totalCount <= 0) return true
        val last = lastVisibleIndex ?: return true
        return last >= totalCount - 2
    }

    /**
     * Decide the active Stand Mode page when the resolved chart key observes an
     * update. Preserves [currentPage] across initial restore, same-chart
     * refreshes, and transient reconnects; resets to 0 ONLY when genuinely
     * switching from one chart key to a different chart key.
     */
    fun resolveStandPageOnChartChange(
        previousChartKey: String?,
        nextChartKey: String?,
        currentPage: Int,
        totalPages: Int,
    ): Int {
        val maxPage = (totalPages - 1).coerceAtLeast(0)
        if (previousChartKey != null && nextChartKey != null && previousChartKey != nextChartKey) {
            return 0
        }
        return currentPage.coerceIn(0, maxPage)
    }
}

/**
 * App-private offline cache for projected transcripts, context summaries,
 * Chat reading anchors, and Stand Mode chart/page positions.
 *
 * Security & privacy invariants:
 * - Lives strictly inside app-private `cacheDir` and `MODE_PRIVATE` prefs.
 * - Stores only settled server-side transcript snapshots and UI positions —
 *   NEVER unsent audio clips or partial STT drafts.
 * - Atomic temp-file + rename writes so process death mid-write never corrupts
 *   a cached score before an airplane flight.
 */
class LocalStateStore(
    private val cacheRootDir: File,
    private val prefs: SharedPreferences? = null,
) {
    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }

    private val transcriptsDir = File(cacheRootDir, "transcripts")
    private val contextsFile = File(cacheRootDir, "contexts.json")

    private val memoryTranscripts = LinkedHashMap<String, List<MobileBlock>>(12, 0.75f, true)
    private val chatAnchors = LinkedHashMap<String, ChatScrollAnchor>(32, 0.75f, true)
    private val standStates = LinkedHashMap<String, StandReadingState>(32, 0.75f, true)

    init {
        loadPersistedMaps()
    }

    @Synchronized
    fun loadContexts(): List<MobileContextSummary> {
        if (!contextsFile.isFile) return emptyList()
        return runCatching {
            json.decodeFromString<List<MobileContextSummary>>(contextsFile.readText(Charsets.UTF_8))
        }.getOrDefault(emptyList())
    }

    @Synchronized
    fun saveContexts(contexts: List<MobileContextSummary>) {
        if (contexts.isEmpty()) return
        writeAtomic(contextsFile, json.encodeToString(contexts))
    }

    @Synchronized
    fun loadTranscript(contextId: String): List<MobileBlock>? {
        val key = sanitizeKey(contextId) ?: return null
        memoryTranscripts[key]?.let { return it }
        val file = File(transcriptsDir, "$key.json")
        if (!file.isFile) return null
        val loaded = runCatching {
            json.decodeFromString<List<MobileBlock>>(file.readText(Charsets.UTF_8))
        }.getOrNull() ?: return null
        putMemoryTranscriptLocked(key, loaded)
        return loaded
    }

    @Synchronized
    fun saveTranscript(contextId: String, blocks: List<MobileBlock>) {
        val key = sanitizeKey(contextId) ?: return
        putMemoryTranscriptLocked(key, blocks)
        val file = File(transcriptsDir, "$key.json")
        writeAtomic(file, json.encodeToString(blocks))
        pruneTranscriptFilesLocked()
    }

    @Synchronized
    fun getChatAnchor(contextId: String): ChatScrollAnchor? {
        val key = sanitizeKey(contextId) ?: return null
        return chatAnchors[key]
    }

    @Synchronized
    fun putChatAnchor(contextId: String, anchor: ChatScrollAnchor) {
        val key = sanitizeKey(contextId) ?: return
        chatAnchors[key] = anchor
        trimMap(chatAnchors, MAX_POSITION_ENTRIES)
    }

    @Synchronized
    fun getStandState(contextId: String): StandReadingState {
        val key = sanitizeKey(contextId) ?: return StandReadingState()
        return standStates[key] ?: StandReadingState()
    }

    @Synchronized
    fun putStandState(contextId: String, state: StandReadingState) {
        val key = sanitizeKey(contextId) ?: return
        standStates[key] = state
        trimMap(standStates, MAX_POSITION_ENTRIES)
    }

    /** Persist in-memory scroll anchors and Stand page positions to app-private prefs. */
    @Synchronized
    fun flushPositions() {
        val p = prefs ?: return
        runCatching {
            val anchorsJson = json.encodeToString(chatAnchors.toMap())
            val standJson = json.encodeToString(standStates.toMap())
            p.edit()
                .putString(KEY_CHAT_ANCHORS, anchorsJson)
                .putString(KEY_STAND_STATES, standJson)
                .apply()
        }
    }

    private fun loadPersistedMaps() {
        val p = prefs ?: return
        runCatching {
            p.getString(KEY_CHAT_ANCHORS, null)?.let { raw ->
                val map = json.decodeFromString<Map<String, ChatScrollAnchor>>(raw)
                chatAnchors.putAll(map)
            }
        }
        runCatching {
            p.getString(KEY_STAND_STATES, null)?.let { raw ->
                val map = json.decodeFromString<Map<String, StandReadingState>>(raw)
                standStates.putAll(map)
            }
        }
    }

    private fun putMemoryTranscriptLocked(key: String, blocks: List<MobileBlock>) {
        memoryTranscripts[key] = blocks
        trimMap(memoryTranscripts, MAX_MEMORY_TRANSCRIPTS)
    }

    private fun pruneTranscriptFilesLocked() {
        val files = transcriptsDir.listFiles { f -> f.isFile && f.name.endsWith(".json") } ?: return
        if (files.size <= MAX_DISK_TRANSCRIPTS) return
        files.sortByDescending { it.lastModified() }
        for (i in MAX_DISK_TRANSCRIPTS until files.size) {
            runCatching { files[i].delete() }
        }
    }

    private fun writeAtomic(target: File, content: String) {
        runCatching {
            target.parentFile?.mkdirs()
            val tmp = File(target.parentFile, "${target.name}.tmp")
            tmp.writeText(content, Charsets.UTF_8)
            if (!tmp.renameTo(target)) {
                target.writeText(content, Charsets.UTF_8)
                tmp.delete()
            }
        }
    }

    private fun sanitizeKey(contextId: String): String? {
        val trimmed = contextId.trim()
        if (trimmed.isEmpty()) return null
        val cleaned = trimmed.filter { it.isLetterOrDigit() || it == '-' || it == '_' }
        return cleaned.takeIf { it.isNotEmpty() }
    }

    private fun <V> trimMap(map: LinkedHashMap<String, V>, max: Int) {
        while (map.size > max) {
            val eldest = map.entries.iterator().next().key
            map.remove(eldest)
        }
    }

    companion object {
        private const val KEY_CHAT_ANCHORS = "local_chat_anchors_v1"
        private const val KEY_STAND_STATES = "local_stand_states_v1"
        private const val MAX_MEMORY_TRANSCRIPTS = 8
        private const val MAX_DISK_TRANSCRIPTS = 8
        private const val MAX_POSITION_ENTRIES = 24
    }
}
