package dev.kaijutsu.android.speech

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import dev.kaijutsu.android.core.AudioFrame
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Native Android PCM mixer and cue player for kernel render cues and tap-to-play
 * CAS audio clips (`48 kHz` stereo signed 16-bit PCM).
 *
 * Invariants ("Within earshot"):
 * - Never acquires [AudioTrack] or [AudioFocusRequest] while idle — arming the
 *   live monitor costs zero battery/audio-focus until a sound actually plays.
 * - Mixes overlapping cues cleanly on one [AudioTrack] and releases focus
 *   after a brief idle tail (~1.2 s of silence).
 * - [stopImmediately] / [flush] silences playback instantly without interrupting
 *   remote model turns.
 * - Registers for [AudioManager.ACTION_AUDIO_BECOMING_NOISY] so unplugging
 *   headphones/Bluetooth stops playback instead of spilling onto the speaker.
 */
class AudioMonitorPlayer(private val context: Context) {
    private val audioManager = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager

    private val _isPlaying = MutableStateFlow(false)
    val isPlaying: StateFlow<Boolean> = _isPlaying.asStateFlow()

    private val _nowPlayingLabel = MutableStateFlow<String?>(null)
    val nowPlayingLabel: StateFlow<String?> = _nowPlayingLabel.asStateFlow()

    private val lock = ReentrantLock()
    private val hasWork = lock.newCondition()

    private class ActiveClip(
        val samples: ShortArray,
        val startFrame: Long,
        val label: String,
    ) {
        var cursorSamples: Int = 0
    }

    private val activeClips = ArrayList<ActiveClip>()
    private var currentFrame: Long = 0L
    private var flushRequested: Boolean = false
    private var stopped: Boolean = false
    private var hasFocus: Boolean = false
    private var noisyReceiverRegistered: Boolean = false
    private var mixerThread: Thread? = null

    private val noisyReceiver = object : BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
            if (intent?.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY) {
                stopImmediately()
            }
        }
    }

    private val audioAttributes: AudioAttributes = AudioAttributes.Builder()
        .setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
        .build()

    private val focusRequest: AudioFocusRequest =
        AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK)
            .setAudioAttributes(audioAttributes)
            .setOnAudioFocusChangeListener { change ->
                if (change == AudioManager.AUDIOFOCUS_LOSS ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT
                ) {
                    stopImmediately()
                }
            }
            .build()

    fun init() {
        if (!noisyReceiverRegistered) {
            context.registerReceiver(
                noisyReceiver,
                IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY),
            )
            noisyReceiverRegistered = true
        }
        lock.withLock {
            if (mixerThread != null) return
            stopped = false
            mixerThread = Thread(::runMixerLoop, "kaijutsu-audio-mix").apply {
                isDaemon = true
                start()
            }
        }
    }

    /**
     * Queue a decoded 48 kHz stereo PCM clip (optionally delayed by [AudioFrame.PlayPcm.delayMs]).
     */
    fun enqueue(frame: AudioFrame.PlayPcm) {
        if (frame.pcm16Le.size < 4) return
        val sampleCount = frame.pcm16Le.size / 2
        val shorts = ShortArray(sampleCount)
        ByteBuffer.wrap(frame.pcm16Le)
            .order(ByteOrder.LITTLE_ENDIAN)
            .asShortBuffer()
            .get(shorts)

        val delayFrames = (frame.delayMs.coerceIn(0L, 10_000L) * SAMPLE_RATE) / 1000L
        lock.withLock {
            if (stopped) return
            // Cap concurrent voices to prevent pathological overload.
            if (activeClips.size >= MAX_VOICES) {
                activeClips.removeAt(0)
            }
            val start = currentFrame + delayFrames
            activeClips.add(ActiveClip(shorts, start, frame.label))
            _nowPlayingLabel.value = frame.label
            hasWork.signalAll()
        }
    }

    /**
     * Immediately silence active and scheduled audio (`RENDER_FLUSH_MIME`,
     * headphone unplug, mic open, or user Quiet tap).
     */
    fun stopImmediately() {
        lock.withLock {
            activeClips.clear()
            flushRequested = true
            hasWork.signalAll()
        }
        _isPlaying.value = false
        _nowPlayingLabel.value = null
    }

    fun flush() = stopImmediately()

    fun shutdown() {
        if (noisyReceiverRegistered) {
            runCatching { context.unregisterReceiver(noisyReceiver) }
            noisyReceiverRegistered = false
        }
        val thread = lock.withLock {
            stopped = true
            activeClips.clear()
            flushRequested = true
            hasWork.signalAll()
            val t = mixerThread
            mixerThread = null
            t
        }
        runCatching { thread?.join(500L) }
        _isPlaying.value = false
        _nowPlayingLabel.value = null
    }

    private fun runMixerLoop() {
        var track: AudioTrack? = null
        val mixBuf = ShortArray(CHUNK_FRAMES * CHANNELS)
        var silentChunks = 0

        try {
            while (true) {
                val shouldFlush: Boolean
                val isEmpty: Boolean
                lock.withLock {
                    while (!stopped && !flushRequested && activeClips.isEmpty() && track == null) {
                        hasWork.await()
                    }
                    if (stopped) return
                    shouldFlush = flushRequested
                    flushRequested = false
                    isEmpty = activeClips.isEmpty()
                }

                if (shouldFlush) {
                    releaseTrackAndFocus(track)
                    track = null
                    silentChunks = 0
                    continue
                }

                if (isEmpty) {
                    silentChunks += 1
                    if (silentChunks >= IDLE_CHUNKS_BEFORE_RELEASE) {
                        releaseTrackAndFocus(track)
                        track = null
                        silentChunks = 0
                        continue
                    }
                } else {
                    silentChunks = 0
                    if (track == null) {
                        val granted = audioManager.requestAudioFocus(focusRequest)
                        if (granted != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                            lock.withLock { activeClips.clear() }
                            _isPlaying.value = false
                            _nowPlayingLabel.value = null
                            continue
                        }
                        hasFocus = true
                        track = createAudioTrack()
                        if (track == null) {
                            releaseTrackAndFocus(null)
                            lock.withLock { activeClips.clear() }
                            continue
                        }
                        track.play()
                        _isPlaying.value = true
                    }
                }

                mixBuf.fill(0)
                lock.withLock {
                    val chunkStart = currentFrame
                    val iter = activeClips.iterator()
                    while (iter.hasNext()) {
                        val clip = iter.next()
                        val relStart = (clip.startFrame - chunkStart).toInt()
                        if (relStart >= CHUNK_FRAMES) {
                            continue
                        }
                        val outStartFrame = relStart.coerceAtLeast(0)
                        var outIdx = outStartFrame * CHANNELS
                        var inIdx = clip.cursorSamples
                        while (outIdx < mixBuf.size && inIdx < clip.samples.size) {
                            val summed = mixBuf[outIdx].toInt() + clip.samples[inIdx].toInt()
                            mixBuf[outIdx] = summed.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort()
                            outIdx += 1
                            inIdx += 1
                        }
                        clip.cursorSamples = inIdx
                        if (clip.cursorSamples >= clip.samples.size) {
                            iter.remove()
                        }
                    }
                    currentFrame += CHUNK_FRAMES
                    if (activeClips.isEmpty()) {
                        _nowPlayingLabel.value = null
                    }
                }

                val activeTrack = track ?: continue
                val written = activeTrack.write(mixBuf, 0, mixBuf.size, AudioTrack.WRITE_BLOCKING)
                if (written < 0) {
                    releaseTrackAndFocus(activeTrack)
                    track = null
                    silentChunks = 0
                }
            }
        } finally {
            releaseTrackAndFocus(track)
        }
    }

    private fun createAudioTrack(): AudioTrack? {
        val minBufBytes = AudioTrack.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT,
        ).coerceAtLeast(CHUNK_FRAMES * CHANNELS * 2 * 4)
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(SAMPLE_RATE)
            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
            .build()
        return runCatching {
            AudioTrack.Builder()
                .setAudioAttributes(audioAttributes)
                .setAudioFormat(format)
                .setBufferSizeInBytes(minBufBytes)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
        }.getOrNull()
    }

    private fun releaseTrackAndFocus(track: AudioTrack?) {
        if (track != null) {
            runCatching {
                track.pause()
                track.flush()
                track.release()
            }
        }
        if (hasFocus) {
            audioManager.abandonAudioFocusRequest(focusRequest)
            hasFocus = false
        }
        _isPlaying.value = false
        _nowPlayingLabel.value = null
    }

    companion object {
        const val SAMPLE_RATE = 48_000
        const val CHANNELS = 2
        // 10 ms per mixing quantum at 48 kHz.
        private const val CHUNK_FRAMES = 480
        // Release AudioTrack + AudioFocus after 1.2 s of silence.
        private const val IDLE_CHUNKS_BEFORE_RELEASE = 120
        private const val MAX_VOICES = 12
    }
}
