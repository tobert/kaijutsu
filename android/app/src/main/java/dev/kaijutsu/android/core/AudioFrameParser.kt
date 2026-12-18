package dev.kaijutsu.android.core

import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Decoded binary frame received from `NativeBridge.pollAudioEvent` /
 * `NativeBridge.fetchCasAudio`.
 *
 * Wire layout mirrors `crates/kaijutsu-android-core/src/audio.rs`:
 * - Tag `0`: UTF-8 error message
 * - Tag `1`: `delayMs (u64 BE)` + `sampleRate (u32 BE)` + `channels (u16 BE)` +
 *            `labelLen (u16 BE)` + `label (UTF-8)` + `pcm16Le (i16 LE interleaved)`
 * - Tag `2`: Flush
 */
sealed class AudioFrame {
    data class PlayPcm(
        val delayMs: Long,
        val sampleRate: Int,
        val channels: Int,
        val label: String,
        val pcm16Le: ByteArray,
    ) : AudioFrame()

    data object Flush : AudioFrame()

    data class Error(val message: String) : AudioFrame()
}

object AudioFrameParser {
    const val TAG_ERROR: Byte = 0
    const val TAG_PLAY_PCM: Byte = 1
    const val TAG_FLUSH: Byte = 2

    fun parse(bytes: ByteArray): AudioFrame {
        if (bytes.isEmpty()) return AudioFrame.Error("empty audio frame")
        return when (bytes[0]) {
            TAG_FLUSH -> AudioFrame.Flush
            TAG_ERROR -> {
                val msg = if (bytes.size > 1) {
                    String(bytes, 1, bytes.size - 1, Charsets.UTF_8)
                } else {
                    "unknown native audio error"
                }
                AudioFrame.Error(msg)
            }
            TAG_PLAY_PCM -> {
                if (bytes.size < 17) {
                    return AudioFrame.Error("truncated audio header (${bytes.size} bytes)")
                }
                val buf = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN)
                buf.position(1)
                val delayMs = buf.long.coerceAtLeast(0L)
                val sampleRate = buf.int
                val channels = buf.short.toInt() and 0xFFFF
                val labelLen = buf.short.toInt() and 0xFFFF
                if (bytes.size < 17 + labelLen) {
                    return AudioFrame.Error("truncated audio label")
                }
                val label = String(bytes, 17, labelLen, Charsets.UTF_8)
                val pcmOffset = 17 + labelLen
                val pcm = bytes.copyOfRange(pcmOffset, bytes.size)
                AudioFrame.PlayPcm(
                    delayMs = delayMs,
                    sampleRate = sampleRate,
                    channels = channels,
                    label = label,
                    pcm16Le = pcm,
                )
            }
            else -> AudioFrame.Error("unknown audio frame tag ${bytes[0]}")
        }
    }
}
