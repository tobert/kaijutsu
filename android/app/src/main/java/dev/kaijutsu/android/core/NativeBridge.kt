package dev.kaijutsu.android.core

/**
 * Thin JNI seam into `libkaijutsu_android_core.so` (`crates/kaijutsu-android-core`).
 *
 * Every method exchanges compact JSON matching `Models.kt`. Rust owns the SSH/RPC
 * transport, reconnection, reconciliation-by-identity, presentation projection,
 * and UnifiedPush payload validation.
 */
object NativeBridge {
    @Volatile
    var isLoaded: Boolean = false
        private set

    init {
        try {
            System.loadLibrary("kaijutsu_android_core")
            isLoaded = true
        } catch (_: UnsatisfiedLinkError) {
            // Allows Compose previews and host unit tests to run before `.so` is built.
            isLoaded = false
        }
    }

    external fun generateKeypair(comment: String): String
    external fun parseNotifyPayload(rawJson: String): String
    external fun connect(configJson: String): String
    external fun disconnect(handle: Long)
    external fun connectionState(handle: Long): String
    external fun waitConnected(handle: Long, timeoutMs: Long): String
    external fun suspend(handle: Long): String
    external fun resume(handle: Long): String
    external fun reconnectNow(handle: Long): String
    external fun listContexts(handle: Long): String
    external fun refreshTranscript(handle: Long, contextId: String, resetBaseline: Boolean): String
    external fun pollTranscript(handle: Long, contextId: String, appliedToken: String?): String
    external fun toggleBlockFold(handle: Long, contextId: String, blockKey: String): String
    external fun sendMessage(handle: Long, contextId: String, text: String, inputSource: String): String
    external fun reconcilePending(handle: Long, pendingId: String): String
    external fun interruptTurn(handle: Long, contextId: String, immediate: Boolean): String
    external fun listAsks(handle: Long, includeHistory: Boolean): String
    external fun decideAsk(handle: Long, requestId: String, actionJson: String, reason: String): String
    external fun setAudioMonitorEnabled(handle: Long, enabled: Boolean): String
    external fun audioMonitorStatus(handle: Long): String
    external fun pollAudioEvent(handle: Long, timeoutMs: Long): ByteArray?
    external fun fetchCasAudio(handle: Long, hash: String, label: String): ByteArray
    external fun fetchCasMedia(handle: Long, hash: String): ByteArray
    external fun uploadAudioClip(
        handle: Long,
        contextId: String,
        wavBytes: ByteArray,
        caption: String,
        triggerTurn: Boolean,
    ): String
    external fun uploadMidiClip(
        handle: Long,
        contextId: String,
        midiBytes: ByteArray,
        durationMs: Long,
        summaryPrompt: String,
        triggerTurn: Boolean,
    ): String
    external fun uploadImageClip(
        handle: Long,
        contextId: String,
        imageBytes: ByteArray,
        caption: String,
        triggerTurn: Boolean,
    ): String
    external fun renderSvgPng(svg: String, maxWidthPx: Int, lightPaperBg: Boolean): ByteArray
    external fun renderAbcPng(abcSource: String, targetWidthPx: Int): ByteArray
    external fun measureAbcSystems(
        abcSource: String,
        targetWidthPx: Int,
        staffScalePct: Int,
        voiceFilter: String,
    ): String
    external fun renderAbcSystemPng(
        abcSource: String,
        systemIndex: Int,
        targetWidthPx: Int,
        staffScalePct: Int,
        voiceFilter: String,
    ): ByteArray
    external fun beatState(handle: Long): String
    external fun updateAudioTelemetry(
        handle: Long,
        route: String,
        measuredLatencyMs: Long,
        latencySource: String,
        manualNudgeMs: Long,
        displayHz: Int,
        underrunCount: Long,
    ): String
    external fun standTelemetry(handle: Long, device: String, mode: String): String
    external fun updateSurfaceState(handle: Long, stateJson: String): String
    external fun setSurfaceAliases(handle: Long, aliasesJson: String): String
    external fun pollSurfaceCommand(handle: Long, timeoutMs: Long): String
    external fun replySurfaceCommand(handle: Long, cueId: String, replyJson: String): String
}
