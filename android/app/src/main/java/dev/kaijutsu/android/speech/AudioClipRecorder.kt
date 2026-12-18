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
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.log10
import kotlin.math.pow
import kotlin.math.sin
import kotlin.math.sqrt

/**
 * Time-frequency spectrogram summary computed from captured mono PCM samples so
 * silence, weak mic gain, and musical/vocal energy are immediately visible.
 *
 * [cells] is column-major (`col * bands + band`), normalized to `0f..1f` over
 * `[-66 dBFS, -6 dBFS]` across log-spaced frequency bands from ~90 Hz to ~7.5 kHz.
 */
class ClipSpectrum(
    val columns: Int,
    val bands: Int,
    val cells: FloatArray,
    val peaks: FloatArray,
    val peakDbfs: Float,
    val rmsDbfs: Float,
) {
    val isSilent: Boolean get() = peakDbfs < -55f
    val isQuiet: Boolean get() = !isSilent && peakDbfs < -24f
}

/** Result of post-capture DC-blocking high-pass + non-clipping peak normalization. */
class AutoLeveledPcm(
    val samples: ShortArray,
    val appliedGainDb: Float,
)

/** Result of upsampling a local clip for preview playback. */
data class LocalPreviewAudio(
    val frame: AudioFrame.PlayPcm,
    val previewBoostDb: Float,
)

/**
 * A locally recorded mono 16-bit PCM WAV clip held strictly in RAM until the
 * person explicitly taps **Save**, **Send**, or **Discard** ("Within earshot"
 * invariant: unsent audio never leaves the device or touches shared storage).
 *
 * Keeps both the untouched raw take and the DC-blocked, peak-normalized take
 * (`Auto-level`, default ON for arm's-length humming/tapping) so toggling
 * `Auto / Raw` redraws the spectral timeline and updates preview + upload
 * instantaneously without re-recording.
 */
class RecordedAudioClip(
    val rawWavBytes: ByteArray,
    val rawPcm16Mono: ShortArray,
    val rawSpectrum: ClipSpectrum,
    val leveledWavBytes: ByteArray,
    val leveledPcm16Mono: ShortArray,
    val leveledSpectrum: ClipSpectrum,
    val autoLevelGainDb: Float,
    val sampleRate: Int,
    val durationMs: Long,
    val useAutoLevel: Boolean = true,
) {
    val activeWavBytes: ByteArray get() = if (useAutoLevel) leveledWavBytes else rawWavBytes
    val activePcm16Mono: ShortArray get() = if (useAutoLevel) leveledPcm16Mono else rawPcm16Mono
    val activeSpectrum: ClipSpectrum get() = if (useAutoLevel) leveledSpectrum else rawSpectrum
    val sizeBytes: Int get() = activeWavBytes.size

    fun withAutoLevel(enabled: Boolean): RecordedAudioClip {
        if (enabled == useAutoLevel) return this
        return RecordedAudioClip(
            rawWavBytes = rawWavBytes,
            rawPcm16Mono = rawPcm16Mono,
            rawSpectrum = rawSpectrum,
            leveledWavBytes = leveledWavBytes,
            leveledPcm16Mono = leveledPcm16Mono,
            leveledSpectrum = leveledSpectrum,
            autoLevelGainDb = autoLevelGainDb,
            sampleRate = sampleRate,
            durationMs = durationMs,
            useAutoLevel = enabled,
        )
    }

    companion object {
        fun fromCapturedPcm(
            rawPcm16Mono: ShortArray,
            sampleRate: Int = WavClipCodec.RECORD_SAMPLE_RATE,
            defaultAutoLevel: Boolean = true,
        ): RecordedAudioClip {
            val dur = WavClipCodec.durationMsForSamples(rawPcm16Mono.size, sampleRate)
            val rawWav = WavClipCodec.encodePcm16MonoWav(rawPcm16Mono, sampleRate)
            val rawSpec = WavClipCodec.computeSpectrum(rawPcm16Mono, sampleRate)
            val leveled = WavClipCodec.autoLevelPcm16(rawPcm16Mono, sampleRate)
            val leveledWav = WavClipCodec.encodePcm16MonoWav(leveled.samples, sampleRate)
            val leveledSpec = WavClipCodec.computeSpectrum(leveled.samples, sampleRate)
            return RecordedAudioClip(
                rawWavBytes = rawWav,
                rawPcm16Mono = rawPcm16Mono,
                rawSpectrum = rawSpec,
                leveledWavBytes = leveledWav,
                leveledPcm16Mono = leveled.samples,
                leveledSpectrum = leveledSpec,
                autoLevelGainDb = leveled.appliedGainDb,
                sampleRate = sampleRate,
                durationMs = dur,
                useAutoLevel = defaultAutoLevel,
            )
        }
    }
}

/** Explicit local audio-clip capture lifecycle, kept strictly separate from STT (`Listen`). */
sealed interface ClipCaptureState {
    data object Idle : ClipCaptureState
    data class Recording(
        val elapsedMs: Long,
        val peakLevel: Float,
        val peakDbfs: Float,
        val recentLevels: List<Float> = emptyList(),
    ) : ClipCaptureState
    data class Staged(val clip: RecordedAudioClip) : ClipCaptureState
    data class Sending(val clip: RecordedAudioClip, val label: String = "Uploading audio clip") : ClipCaptureState
}

/**
 * Pure-Kotlin RIFF/WAVE encoder, post-capture DC-block + Auto-level normalizer,
 * log-frequency STFT spectral analyzer, and 48 kHz stereo preview upsampler so
 * recorded clips can be inspected and previewed locally through
 * [AudioMonitorPlayer] before uploading, and unit-tested on the JVM without
 * Android framework mocks.
 */
object WavClipCodec {
    const val RECORD_SAMPLE_RATE: Int = 16_000
    const val PREVIEW_SAMPLE_RATE: Int = 48_000
    const val MAX_DURATION_MS: Long = 60_000L
    const val MAX_SAMPLES: Int = ((RECORD_SAMPLE_RATE.toLong() * MAX_DURATION_MS) / 1000L).toInt()
    const val PREVIEW_LABEL: String = "Local clip preview"

    private const val FFT_SIZE: Int = 256
    private const val DB_FLOOR: Float = -66f
    private const val DB_CEIL: Float = -6f
    private const val DC_BLOCK_HZ: Double = 30.0
    private const val AUTO_LEVEL_TARGET_DBFS: Double = -3.0
    private const val AUTO_LEVEL_SILENCE_GATE_DBFS: Double = -58.0
    private const val AUTO_LEVEL_MAX_GAIN_DB: Double = 28.0

    private val hannWindow: FloatArray = FloatArray(FFT_SIZE) { i ->
        (0.5 * (1.0 - cos(2.0 * PI * i / (FFT_SIZE - 1)))).toFloat()
    }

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

    /**
     * Post-capture leveling tailored for humming, voice, and tapping on a
     * tablet/phone mic:
     * 1. Single-pole ~30 Hz DC-blocking high-pass filter (removes dock/handling
     *    rumble and DC offset while leaving all musical pitch untouched).
     * 2. Constant non-clipping peak gain targeting `-3 dBFS`, capped at `+28 dB`,
     *    and skipped below `-58 dBFS` so dead silence is never amplified into hiss.
     *
     * Preserves musical dynamics and transient attacks with zero AGC pumping.
     */
    fun autoLevelPcm16(
        samples: ShortArray,
        sampleRate: Int = RECORD_SAMPLE_RATE,
    ): AutoLeveledPcm {
        if (samples.isEmpty() || sampleRate <= 0) {
            return AutoLeveledPcm(ShortArray(0), 0f)
        }
        val r = exp(-2.0 * PI * DC_BLOCK_HZ / sampleRate.toDouble())
        val hp = DoubleArray(samples.size)
        var prevX = samples[0].toDouble()
        var prevY = 0.0
        var peak = 0.0
        for (i in samples.indices) {
            val x = samples[i].toDouble()
            val y = x - prevX + r * prevY
            prevX = x
            prevY = y
            hp[i] = y
            val a = abs(y)
            if (a > peak) peak = a
        }

        val peakDbfs = linearToDbfs(peak / 32768.0).toDouble()
        val gainDb = if (peakDbfs > AUTO_LEVEL_SILENCE_GATE_DBFS && peakDbfs < AUTO_LEVEL_TARGET_DBFS - 1.0) {
            (AUTO_LEVEL_TARGET_DBFS - peakDbfs).coerceIn(0.0, AUTO_LEVEL_MAX_GAIN_DB)
        } else {
            0.0
        }
        val gain = 10.0.pow(gainDb / 20.0)
        val out = ShortArray(samples.size) { i ->
            (hp[i] * gain)
                .toInt()
                .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt())
                .toShort()
        }
        return AutoLeveledPcm(out, gainDb.toFloat())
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

    /** Convert normalized linear amplitude (`0..1`) to dBFS, clamped at `-96 dBFS`. */
    fun linearToDbfs(amp: Double): Float {
        if (amp <= 1e-5) return -96f
        return (20.0 * log10(amp)).toFloat().coerceIn(-96f, 0f)
    }

    /** Normalized dB meter (`0f..1f` spanning `-60 dBFS..0 dBFS`) for live recording bars. */
    fun dbfsToMeter(dbfs: Float): Float {
        return ((dbfs + 60f) / 60f).coerceIn(0f, 1f)
    }

    /**
     * Compute a compact log-frequency spectrogram ([columns] time slices × [bands]
     * frequency bands) plus per-column peak envelope and global peak/RMS dBFS.
     */
    fun computeSpectrum(
        samples: ShortArray,
        sampleRate: Int = RECORD_SAMPLE_RATE,
        columns: Int = 72,
        bands: Int = 16,
    ): ClipSpectrum {
        val cols = columns.coerceIn(16, 160)
        val numBands = bands.coerceIn(8, 32)
        val cells = FloatArray(cols * numBands)
        val peaks = FloatArray(cols)
        if (samples.isEmpty() || sampleRate <= 0) {
            return ClipSpectrum(cols, numBands, cells, peaks, -96f, -96f)
        }

        var maxAbs = 0
        var sumSq = 0.0
        for (s in samples) {
            val a = abs(s.toInt())
            if (a > maxAbs) maxAbs = a
            val norm = s.toDouble() / 32768.0
            sumSq += norm * norm
        }
        val peakDbfs = linearToDbfs(maxAbs.toDouble() / 32768.0)
        val rmsDbfs = linearToDbfs(sqrt(sumSq / samples.size.toDouble()))

        // Precompute log-spaced FFT bin edges from ~90 Hz to 95% Nyquist.
        val nyquist = sampleRate / 2.0
        val fMin = 90.0.coerceAtMost(nyquist * 0.2)
        val fMax = (nyquist * 0.95).coerceAtLeast(fMin * 2.0)
        val halfFft = FFT_SIZE / 2
        val binEdges = IntArray(numBands + 1)
        for (b in 0..numBands) {
            val frac = b.toDouble() / numBands.toDouble()
            val freq = fMin * (fMax / fMin).pow(frac)
            val bin = ((freq / nyquist) * halfFft).toInt().coerceIn(1, halfFft - 1)
            binEdges[b] = bin
        }

        val real = FloatArray(FFT_SIZE)
        val imag = FloatArray(FFT_SIZE)
        val samplesPerCol = samples.size.toDouble() / cols.toDouble()

        for (c in 0 until cols) {
            val start = (c * samplesPerCol).toInt().coerceIn(0, samples.lastIndex)
            val end = (((c + 1) * samplesPerCol).toInt()).coerceIn(start + 1, samples.size)
            var colPeak = 0
            for (i in start until end) {
                val a = abs(samples[i].toInt())
                if (a > colPeak) colPeak = a
            }
            peaks[c] = dbfsToMeter(linearToDbfs(colPeak.toDouble() / 32768.0))

            // Center a 256-sample Hann-windowed FFT frame inside this time column.
            val center = (start + end) / 2
            val frameStart = (center - FFT_SIZE / 2).coerceIn(0, (samples.size - FFT_SIZE).coerceAtLeast(0))
            for (i in 0 until FFT_SIZE) {
                val idx = frameStart + i
                val v = if (idx < samples.size) samples[idx].toFloat() / 32768f else 0f
                real[i] = v * hannWindow[i]
                imag[i] = 0f
            }
            fftInPlace(real, imag)

            for (b in 0 until numBands) {
                val lo = binEdges[b]
                val hi = binEdges[b + 1].coerceAtLeast(lo + 1).coerceAtMost(halfFft)
                var magSum = 0.0
                var count = 0
                for (k in lo until hi) {
                    val re = real[k].toDouble()
                    val im = imag[k].toDouble()
                    magSum += sqrt(re * re + im * im)
                    count += 1
                }
                // Normalize by FFT_SIZE/4 (Hann coherent gain ≈ 0.5, single-sided = 2/N).
                val avgMag = if (count > 0) (magSum / count) / (FFT_SIZE / 4.0) else 0.0
                val db = linearToDbfs(avgMag)
                val norm = ((db - DB_FLOOR) / (DB_CEIL - DB_FLOOR)).coerceIn(0f, 1f)
                cells[c * numBands + b] = norm
            }
        }

        return ClipSpectrum(
            columns = cols,
            bands = numBands,
            cells = cells,
            peaks = peaks,
            peakDbfs = peakDbfs,
            rmsDbfs = rmsDbfs,
        )
    }

    /**
     * Convert the clip's active PCM (auto-leveled or raw, WYSIWYG) into a
     * 48 kHz stereo signed 16-bit PCM [AudioFrame.PlayPcm] for [AudioMonitorPlayer].
     */
    fun buildLocalPreview(
        clip: RecordedAudioClip,
        label: String = PREVIEW_LABEL,
    ): LocalPreviewAudio {
        val src = clip.activePcm16Mono
        if (src.isEmpty() || clip.sampleRate <= 0) {
            return LocalPreviewAudio(
                frame = AudioFrame.PlayPcm(
                    delayMs = 0L,
                    sampleRate = PREVIEW_SAMPLE_RATE,
                    channels = 2,
                    label = label,
                    pcm16Le = ByteArray(0),
                ),
                previewBoostDb = 0f,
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
        return LocalPreviewAudio(
            frame = AudioFrame.PlayPcm(
                delayMs = 0L,
                sampleRate = PREVIEW_SAMPLE_RATE,
                channels = 2,
                label = label,
                pcm16Le = out.array(),
            ),
            previewBoostDb = if (clip.useAutoLevel) clip.autoLevelGainDb else 0f,
        )
    }

    /** Convenience wrapper returning just the [AudioFrame.PlayPcm]. */
    fun buildLocalPreviewFrame(clip: RecordedAudioClip, label: String = PREVIEW_LABEL): AudioFrame.PlayPcm {
        return buildLocalPreview(clip, label = label).frame
    }

    /** Normalized linear peak (`0f..1f`) for one PCM read chunk. */
    fun peakLevel(buffer: ShortArray, count: Int): Float {
        if (count <= 0) return 0f
        var peak = 0
        for (i in 0 until count.coerceAtMost(buffer.size)) {
            val v = abs(buffer[i].toInt())
            if (v > peak) peak = v
        }
        return (peak.toFloat() / 32767f).coerceIn(0f, 1f)
    }

    /** In-place iterative Cooley-Tukey radix-2 FFT (power-of-two length). */
    private fun fftInPlace(real: FloatArray, imag: FloatArray) {
        val n = real.size
        var j = 0
        for (i in 1 until n) {
            var bit = n shr 1
            while ((j and bit) != 0) {
                j = j xor bit
                bit = bit shr 1
            }
            j = j xor bit
            if (i < j) {
                val tr = real[i]
                real[i] = real[j]
                real[j] = tr
                val ti = imag[i]
                imag[i] = imag[j]
                imag[j] = ti
            }
        }
        var len = 2
        while (len <= n) {
            val half = len shr 1
            val angle = -2.0 * PI / len
            val wStepRe = cos(angle).toFloat()
            val wStepIm = sin(angle).toFloat()
            var start = 0
            while (start < n) {
                var wRe = 1f
                var wIm = 0f
                for (k in 0 until half) {
                    val uRe = real[start + k]
                    val uIm = imag[start + k]
                    val vRe = real[start + k + half] * wRe - imag[start + k + half] * wIm
                    val vIm = real[start + k + half] * wIm + imag[start + k + half] * wRe
                    real[start + k] = uRe + vRe
                    imag[start + k] = uIm + vIm
                    real[start + k + half] = uRe - vRe
                    imag[start + k + half] = uIm - vIm
                    val nextRe = wRe * wStepRe - wIm * wStepIm
                    val nextIm = wRe * wStepIm + wIm * wStepRe
                    wRe = nextRe
                    wIm = nextIm
                }
                start += len
            }
            len = len shl 1
        }
    }
}

/**
 * Explicit raw-audio clip recorder (`16 kHz` mono 16-bit PCM WAV, capped at 60 s)
 * for humming, tapping, or voice notes sent directly to multimodal contexts.
 *
 * Uses [MediaRecorder.AudioSource.CAMCORDER] (far-field mic tuning without
 * voice-call noise gating that suppresses sustained humming or rhythmic taps),
 * falling back cleanly to [MediaRecorder.AudioSource.MIC] if unavailable.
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
    private fun openAudioRecord(bufBytes: Int): Result<AudioRecord> {
        val sources = intArrayOf(
            MediaRecorder.AudioSource.CAMCORDER,
            MediaRecorder.AudioSource.MIC,
        )
        var lastError: Throwable? = null
        for (source in sources) {
            val rec = try {
                AudioRecord(
                    source,
                    WavClipCodec.RECORD_SAMPLE_RATE,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    bufBytes,
                )
            } catch (t: Throwable) {
                lastError = t
                null
            }
            if (rec != null) {
                if (rec.state == AudioRecord.STATE_INITIALIZED) {
                    return Result.success(rec)
                }
                runCatching { rec.release() }
            }
        }
        return Result.failure(lastError ?: IllegalStateException("AudioRecord failed to initialize"))
    }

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
        val recorder = openAudioRecord(bufBytes).getOrElse { return Result.failure(it) }

        recordingFlag = true
        _state.value = ClipCaptureState.Recording(elapsedMs = 0L, peakLevel = 0f, peakDbfs = -96f)

        val thread = Thread({
            val pcmOut = ByteArrayOutputStream(WavClipCodec.RECORD_SAMPLE_RATE * 2 * 4)
            val chunk = ShortArray(1024)
            val recent = ArrayDeque<Float>(LIVE_HISTORY_LEN)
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
                        val dbfs = WavClipCodec.linearToDbfs(peak.toDouble())
                        val meter = WavClipCodec.dbfsToMeter(dbfs)
                        if (recent.size >= LIVE_HISTORY_LEN) {
                            recent.removeFirst()
                        }
                        recent.addLast(meter)
                        _state.value = ClipCaptureState.Recording(
                            elapsedMs = elapsed,
                            peakLevel = meter,
                            peakDbfs = dbfs,
                            recentLevels = recent.toList(),
                        )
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
                // At least 200 ms captured -> stage locally (Auto-level default ON, Raw 1-tap away).
                val rawBytes = pcmOut.toByteArray()
                val shorts = ShortArray(rawBytes.size / 2)
                ByteBuffer.wrap(rawBytes).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer().get(shorts)
                _state.value = ClipCaptureState.Staged(
                    RecordedAudioClip.fromCapturedPcm(
                        rawPcm16Mono = shorts,
                        sampleRate = WavClipCodec.RECORD_SAMPLE_RATE,
                        defaultAutoLevel = true,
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

    /** Toggle between post-capture Auto-level and untouched Raw PCM on a staged clip. */
    fun toggleAutoLevel() {
        val cur = _state.value as? ClipCaptureState.Staged ?: return
        _state.value = ClipCaptureState.Staged(cur.clip.withAutoLevel(!cur.clip.useAutoLevel))
    }

    fun markSending(clip: RecordedAudioClip, label: String = "Uploading audio clip") {
        _state.value = ClipCaptureState.Sending(clip, label)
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

    companion object {
        private const val LIVE_HISTORY_LEN = 48
    }
}
