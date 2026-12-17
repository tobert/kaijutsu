package dev.kaijutsu.android.speech

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.Locale
import java.util.concurrent.atomic.AtomicInteger

/**
 * Opt-in, immediately interruptible local Android TextToSpeech playback.
 *
 * Invariants ("Within earshot"):
 * - Speaker defaults to OFF.
 * - Speaks ONLY fresh public assistant responses passed by Rust (`fresh_public_replies`).
 * - [stopImmediately] halts active and queued speech without interrupting the remote model turn.
 * - Call [stopImmediately] BEFORE opening the microphone (no reliance on echo cancellation).
 * - Registers for [AudioManager.ACTION_AUDIO_BECOMING_NOISY] so headphone/Bluetooth
 *   disconnect pauses playback instead of spilling onto the phone speaker.
 */
class SpeechPlayer(private val context: Context) {
    private val audioManager = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager

    private val _isSpeaking = MutableStateFlow(false)
    val isSpeaking: StateFlow<Boolean> = _isSpeaking.asStateFlow()

    private val _isAvailable = MutableStateFlow(false)
    val isAvailable: StateFlow<Boolean> = _isAvailable.asStateFlow()

    private var tts: TextToSpeech? = null
    private var noisyReceiverRegistered = false
    private val queuedUtterances = AtomicInteger(0)

    private val noisyReceiver = object : BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
            if (intent?.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY) {
                stopImmediately()
            }
        }
    }

    private val focusRequest: AudioFocusRequest =
        AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_ASSISTANT)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build()
            )
            .setOnAudioFocusChangeListener { change ->
                if (change == AudioManager.AUDIOFOCUS_LOSS ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT
                ) {
                    stopImmediately()
                }
            }
            .build()

    fun init() {
        if (tts != null) return
        tts = TextToSpeech(context.applicationContext) { status ->
            if (status == TextToSpeech.SUCCESS) {
                val engine = tts ?: return@TextToSpeech
                engine.language = Locale.getDefault()
                // Prefer an offline local voice when present.
                engine.voices
                    ?.firstOrNull { !it.isNetworkConnectionRequired && it.locale.language == Locale.getDefault().language }
                    ?.let { engine.voice = it }
                engine.setOnUtteranceProgressListener(object : UtteranceProgressListener() {
                    override fun onStart(utteranceId: String?) {
                        _isSpeaking.value = true
                    }

                    override fun onDone(utteranceId: String?) {
                        if (queuedUtterances.decrementAndGet() <= 0) {
                            queuedUtterances.set(0)
                            _isSpeaking.value = false
                            releaseFocus()
                        }
                    }

                    @Deprecated("Deprecated in Java")
                    override fun onError(utteranceId: String?) {
                        if (queuedUtterances.decrementAndGet() <= 0) {
                            queuedUtterances.set(0)
                            _isSpeaking.value = false
                            releaseFocus()
                        }
                    }
                })
                _isAvailable.value = true
            } else {
                _isAvailable.value = false
            }
        }

        if (!noisyReceiverRegistered) {
            context.registerReceiver(
                noisyReceiver,
                IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY),
            )
            noisyReceiverRegistered = true
        }
    }

    fun speak(utteranceId: String, text: String) {
        val engine = tts ?: return
        if (!_isAvailable.value || text.isBlank()) return
        val granted = audioManager.requestAudioFocus(focusRequest)
        if (granted != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) return
        queuedUtterances.incrementAndGet()
        val rc = engine.speak(text, TextToSpeech.QUEUE_ADD, null, utteranceId)
        if (rc != TextToSpeech.SUCCESS) {
            if (queuedUtterances.decrementAndGet() <= 0) {
                queuedUtterances.set(0)
                _isSpeaking.value = false
                releaseFocus()
            }
        }
    }

    /**
     * Halt current and queued playback immediately. Distinct from interrupting
     * the remote model turn.
     */
    fun stopImmediately() {
        queuedUtterances.set(0)
        tts?.stop()
        _isSpeaking.value = false
        releaseFocus()
    }

    fun shutdown() {
        stopImmediately()
        if (noisyReceiverRegistered) {
            runCatching { context.unregisterReceiver(noisyReceiver) }
            noisyReceiverRegistered = false
        }
        tts?.shutdown()
        tts = null
        _isAvailable.value = false
    }

    private fun releaseFocus() {
        audioManager.abandonAudioFocusRequest(focusRequest)
    }
}
