package dev.kaijutsu.android.speech

import android.content.Context
import android.os.Build
import android.os.SystemClock
import androidx.annotation.RequiresApi
import com.google.mlkit.genai.common.audio.AudioSource
import com.google.mlkit.genai.speechrecognition.SpeechRecognition
import com.google.mlkit.genai.speechrecognition.SpeechRecognizer
import com.google.mlkit.genai.speechrecognition.SpeechRecognizerOptions
import com.google.mlkit.genai.speechrecognition.SpeechRecognizerResponse
import com.google.mlkit.genai.speechrecognition.speechRecognizerRequest
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.catch
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.onCompletion
import java.util.Locale

/**
 * Word-level timestamp relative to recognition capture start (monotonic clock).
 */
data class WordTimingEvent(
    val word: String,
    val offsetMs: Long,
)

/**
 * Streaming events from an on-device speech recognizer.
 *
 * Invariants ("Within earshot"):
 * - On-device only; never silently falls back to cloud recognition.
 * - Silence may emit [FinalSegment], never auto-sends.
 */
sealed interface SpeechEvent {
    data class Partial(val text: String, val monotonicMs: Long) : SpeechEvent
    data class FinalSegment(
        val text: String,
        val wordTimings: List<WordTimingEvent>,
        val monotonicMs: Long,
    ) : SpeechEvent
    data class AudioLevel(val rmsDb: Float) : SpeechEvent
    data class Error(val message: String) : SpeechEvent
    data object Completed : SpeechEvent
}

interface OnDeviceSpeechEngine {
    /**
     * Start foreground microphone recognition and emit streaming events.
     * Canceling collection closes the microphone immediately.
     */
    fun listen(locale: Locale = Locale.getDefault()): Flow<SpeechEvent>

    fun close()
}

/**
 * Primary recognizer: ML Kit GenAI Speech Recognition (`AudioSource.fromMic()`).
 *
 * Strictly on-device (no cloud fallback). Requires Android 12+ (API 31) and
 * on-device model availability.
 */
@RequiresApi(Build.VERSION_CODES.S)
class MlKitGenAiSpeechEngine(
    private val context: Context,
) : OnDeviceSpeechEngine {

    private var recognizer: SpeechRecognizer? = null

    override fun listen(locale: Locale): Flow<SpeechEvent> = flow {
        var source: AudioSource? = null
        try {
            val options = SpeechRecognizerOptions.builder().apply {
                this.locale = locale
            }.build()
            val client = recognizer ?: SpeechRecognition.getClient(options).also { recognizer = it }

            val micSource = AudioSource.fromMic()
            source = micSource
            val request = speechRecognizerRequest {
                audioSource = micSource
                recognitionOptions {
                    enableWordTiming = true
                }
            }

            client.startRecognition(request)
                .onCompletion { micSource.close() }
                .catch { e -> emit(SpeechEvent.Error(e.message ?: "On-device recognition failed")) }
                .collect { response ->
                    val nowMono = SystemClock.elapsedRealtime()
                    when (response) {
                        is SpeechRecognizerResponse.PartialTextResponse -> {
                            emit(SpeechEvent.Partial(response.text, nowMono))
                        }
                        is SpeechRecognizerResponse.FinalTextResponse -> {
                            val timings = response.wordTimings.map { wt ->
                                WordTimingEvent(wt.text, wt.timestampMs)
                            }
                            emit(SpeechEvent.FinalSegment(response.text, timings, nowMono))
                        }
                        is SpeechRecognizerResponse.AudioLevelResponse -> {
                            emit(SpeechEvent.AudioLevel(response.audioLevel.toFloat()))
                        }
                        is SpeechRecognizerResponse.ErrorResponse -> {
                            emit(SpeechEvent.Error(response.e.message ?: response.e.toString()))
                        }
                        is SpeechRecognizerResponse.CompletedResponse -> {
                            emit(SpeechEvent.Completed)
                        }
                    }
                }
        } catch (ce: CancellationException) {
            throw ce
        } catch (t: Throwable) {
            emit(SpeechEvent.Error(t.message ?: "On-device recognition unavailable"))
        } finally {
            runCatching { source?.close() }
        }
    }

    override fun close() {
        recognizer?.close()
        recognizer = null
    }
}
