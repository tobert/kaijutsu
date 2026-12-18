package dev.kaijutsu.android.speech

import android.annotation.SuppressLint
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import dev.kaijutsu.android.core.AudioFrame
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.abs

/**
 * A locally recorded mono 16-bit PCM WAV clip held strictly in RAM until the
 * person explicitly taps **Send clip** or **Discard** ("Within earshot"
 * invariant: unsent audio never leaves the device or touches shared storage).
 */
class RecordedAudioClip(
    val wavBytes: ByteArray,
    val pcm16Mono: ShortArray,
    val sampleRate: Int,
    val durationMs: Long,
) {
    val sizeBytes: Int get() = wavBytes.size
}

/** Explicit local audio-clip capture lifecycle, kept strictly separate from STT (`Listen`). */
sealed interface ClipCaptureState {
    data object Idle : ClipCaptureState
    data class Recording(val elapsedMs: Long, val peakLevel: Float) : ClipCaptureState
    data class Staged(val clip: RecordedAudioClip) : ClipCaptureState
    data class Sending(val clip: RecordedAudioClip) : ClipCaptureState
}

/**
 * Pure-Kotlin RIFF/WAVE encoder and 48 kHz stereo preview upsampler so recorded
 * clips can be previewed locally through [AudioMonitorPlayer] before uploading,
 * and unit-tested on the JVM without Android framework mocks.
 */
object WavClipCodec {
    const val RECORD_SAMPLE_RATE: Int = 16_000
    const val PREVIEW_SAMPLE_RATE: Int = 48_000
    const val MAX_DURATION_MS: Long = 60_000L
    const val MAX_SAMPLES: Int = ((RECORD_SAMPLE_RATE.toLong() * MAX_DURATION_MS) / 1000L).toInt()

    /** Encode signed 16-bit mono PCM samples into a canonical 44-byte-header RIFF/WAVE file. */
    fun encodePcm16MonoWav(samples: ShortArray, sampleRate: Int = RECORD_SAMPLE_RATE): ByteArray {
        val dataBytes = samples.size * 2
        val buf = ByteBuffer.allocate(44 + dataBytes).order(ByteOrder.LITTLE_ENDIAN)
        buf.put('R'.code.toByte())
        buf.put('I'.code.toByte())
        buf.put('F'.code.toByte())
        buf.put('F'.code.toByte())
        buf.putInt(36 + dataBytes)
        buf.put('W'.code.toByte())
        buf.put('A'.code.toByte())
        buf.put('V'.code.toByte())
        buf.put('E'.code.toByte())
        buf.put('f'.code.toByte())
        buf.put('m'.code.toByte())
        buf.put('t'.code.toByte())
        buf.put(' '.code.toByte())
        buf.putInt(16) // PCM fmt chunk size
        buf.putShort(1) // PCM format
        buf.putShort(1) // mono
        buf.putInt(sampleRate)
        buf.putInt(sampleRate * 2) // byte rate
        buf.putShort(2) // block align
        buf.putShort(16) // bits per sample
        buf.put('d'.code.toByte())
        buf.put('a'.code.toByte())
        buf.put('t'.code.toByte())
        buf.put('a'.code.toByte())
        buf.putInt(dataBytes)
        for (s in samples) {
            buf.putShort(s)
        }
        return buf.array()
    }

    /** Compute duration in milliseconds for [sampleCount] mono samples at [sampleRate]. */
    fun durationMsForSamples(sampleCount: Int, sampleRate: Int = RECORD_SAMPLE_RATE): Long {
        if (sampleCount <= 0 || sampleRate <= 0) return 0L
        return (sampleCount.toLong() * 1000L) / sampleRate.toLong()
    }

    /** Format milliseconds cleanly for compact chips (`0.8s`, `4.2s`, `1:00`). */
    fun formatDuration(durationMs: Long): String {
        val clamped = durationMs.coerceAtLeast(0L)
        val totalTenths = (clamped + 50L) / 100L
        if (totalTenths < 600L) {
            return "${totalTenths / 10}.${totalTenths % 10}s"
        }
        val totalSecs = clamped / 1000L
        val mins = totalSecs / 60L
        val secs = totalSecs % 60L
        return "%d:%02d".format(mins, secs)
    }

    /**
     * Convert a recorded mono clip into a 48 kHz stereo signed 16-bit PCM
     * [AudioFrame.PlayPcm] ready for immediate local preview in [AudioMonitorPlayer].
     */
    fun buildLocalPreviewFrame(clip: RecordedAudioClip, label: String = "Local clip preview"): AudioFrame.PlayPcm {
        val src = clip.pcm16Mono
        if (src.isEmpty() || clip.sampleRate <= 0) {
            return AudioFrame.PlayPcm(
                delayMs = 0L,
                sampleRate = PREVIEW_SAMPLE_RATE,
                channels = 2,
                label = label,
                pcm16Le = ByteArray(0),
            )
        }
        val outFrames = ((src.size.toLong() * PREVIEW_SAMPLE_RATE) / clip.sampleRate).toInt().coerceAtLeast(1)
        val out = ByteBuffer.allocate(outFrames * 4).order(ByteOrder.LITTLE_ENDIAN)
        val ratio = src.size.toDouble() / outFrames.toDouble()
        for (i in 0 until outFrames) {
            val pos = i * ratio
            val idx0 = pos.toInt().coerceIn(0, src.lastIndex)
            val idx1 = (idx0 + 1).coerceAtMost(src.lastIndex)
            val frac = pos - idx0
            val interpolated = (src[idx0] * (1.0 - frac) + src[idx1] * frac)
                .toInt()
                .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt())
                .toShort()
            out.putShort(interpolated) // L
            out.putShort(interpolated) // R
        }
        return AudioFrame.PlayPcm(
            delayMs = 0L,
            sampleRate = PREVIEW_SAMPLE_RATE,
            channels = 2,
            label = label,
            pcm16Le = out.array(),
        )
    }

    /** Normalized peak meter (`0f..1f`) for one PCM read chunk. */
    fun peakLevel(buffer: ShortArray, count: Int): Float {
        if (count <= 0) return 0f
        var peak = 0
        for (i in 0 until count.coerceAtMost(buffer.size)) {
            val v = abs(buffer[i].toInt())
            if (v > peak) peak = v
        }
        return (peak.toFloat() / 32767f).coerceIn(0f, 1f)
    }
}

/**
 * Explicit raw-audio clip recorder (`16 kHz` mono 16-bit PCM WAV, capped at 60 s)
 * for humming, playing an instrument phrase, or sending a voice clip directly to
 * multimodal contexts.
 *
 * Strictly separate from [SpeechEngine] (`Listen`). Caller is responsible for
 * holding `RECORD_AUDIO` permission and stopping playback / STT before calling
 * [start].
 */
class AudioClipRecorder {
    private val _state = MutableStateFlow<ClipCaptureState>(ClipCaptureState.Idle)
    val state: StateFlow<ClipCaptureState> = _state.asStateFlow()

    @Volatile
    private var recordingFlag = false
    private var recordThread: Thread? = null

    @SuppressLint("MissingPermission")
    fun start(): Result<Unit> {
        if (recordingFlag) return Result.success(Unit)
        val minBuf = AudioRecord.getMinBufferSize(
            WavClipCodec.RECORD_SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBuf <= 0) {
            return Result.failure(IllegalStateException("AudioRecord unavailable on this device"))
        }
        val bufBytes = (minBuf * 2).coerceAtLeast(4096)
        val recorder = try {
            AudioRecord(
                MediaRecorder.AudioSource.MIC,
                WavClipCodec.RECORD_SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                bufBytes,
            )
        } catch (t: Throwable) {
            return Result.failure(t)
        }
        if (recorder.state != AudioRecord.STATE_INITIALIZED) {
            runCatching { recorder.release() }
            return Result.failure(IllegalStateException("AudioRecord failed to initialize"))
        }

        recordingFlag = true
        _state.value = ClipCaptureState.Recording(elapsedMs = 0L, peakLevel = 0f)

        val thread = Thread({
            val pcmOut = ByteArrayOutputStream(WavClipCodec.RECORD_SAMPLE_RATE * 2 * 4)
            val chunk = ShortArray(1024)
            var totalSamples = 0
            try {
                recorder.startRecording()
                while (recordingFlag && totalSamples < WavClipCodec.MAX_SAMPLES) {
                    val read = recorder.read(chunk, 0, chunk.size)
                    if (read > 0) {
                        val remaining = WavClipCodec.MAX_SAMPLES - totalSamples
                        val take = read.coerceAtMost(remaining)
                        val byteBuf = ByteBuffer.allocate(take * 2).order(ByteOrder.LITTLE_ENDIAN)
                        for (i in 0 until take) {
                            byteBuf.putShort(chunk[i])
                        }
                        pcmOut.write(byteBuf.array())
                        totalSamples += take
                        val elapsed = WavClipCodec.durationMsForSamples(totalSamples)
                        val peak = WavClipCodec.peakLevel(chunk, take)
                        _state.value = ClipCaptureState.Recording(elapsedMs = elapsed, peakLevel = peak)
                    } else if (read < 0) {
                        break
                    }
                }
            } catch (_: Throwable) {
                // Fall through to clean release and stage whatever valid samples arrived.
            } finally {
                recordingFlag = false
                runCatching { recorder.stop() }
                runCatching { recorder.release() }
            }

            if (totalSamples >= WavClipCodec.RECORD_SAMPLE_RATE / 5) {
                // At least 200 ms captured -> stage locally for review/preview/send.
                val rawBytes = pcmOut.toByteArray()
                val shorts = ShortArray(rawBytes.size / 2)
                ByteBuffer.wrap(rawBytes).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer().get(shorts)
                val wav = WavClipCodec.encodePcm16MonoWav(shorts, WavClipCodec.RECORD_SAMPLE_RATE)
                val dur = WavClipCodec.durationMsForSamples(shorts.size, WavClipCodec.RECORD_SAMPLE_RATE)
                _state.value = ClipCaptureState.Staged(
                    RecordedAudioClip(
                        wavBytes = wav,
                        pcm16Mono = shorts,
                        sampleRate = WavClipCodec.RECORD_SAMPLE_RATE,
                        durationMs = dur,
                    ),
                )
            } else {
                // Too short (< 200 ms) — discard silently rather than staging noise.
                _state.value = ClipCaptureState.Idle
            }
        }, "kaijutsu-clip-rec").apply {
            isDaemon = true
            start()
        }
        recordThread = thread
        return Result.success(Unit)
    }

    /** Stop recording cleanly; transitions to [ClipCaptureState.Staged] when >= 200 ms captured. */
    fun stop() {
        recordingFlag = false
        val t = recordThread
        recordThread = null
        if (t != null && t !== Thread.currentThread()) {
            runCatching { t.join(500L) }
        }
    }

    fun markSending(clip: RecordedAudioClip) {
        _state.value = ClipCaptureState.Sending(clip)
    }

    fun restoreStaged(clip: RecordedAudioClip) {
        _state.value = ClipCaptureState.Staged(clip)
    }

    /** Discard any active recording or staged clip from memory. */
    fun discard() {
        stop()
        _state.value = ClipCaptureState.Idle
    }

    fun shutdown() {
        discard()
    }
}
