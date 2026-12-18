package dev.kaijutsu.android.speech

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.os.Handler
import android.os.Looper
import dev.kaijutsu.android.core.AudioFrame
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock
import kotlin.math.roundToLong

data class AudioHardwareMetrics(
    val route: String = "speaker",
    val measuredLatencyMs: Long = 40L,
    val latencySource: String = "route_estimate",
    val underrunCount: Long = 0L,
)

/** Live playback progress of the active clip for timeline playhead rendering. */
data class PlaybackProgress(
    val label: String,
    val positionMs: Long,
    val durationMs: Long,
) {
    val fraction: Float
        get() = if (durationMs <= 0L) 0f else (positionMs.toFloat() / durationMs.toFloat()).coerceIn(0f, 1f)
}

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

    private val _playbackProgress = MutableStateFlow<PlaybackProgress?>(null)
    val playbackProgress: StateFlow<PlaybackProgress?> = _playbackProgress.asStateFlow()

    private val _hardwareMetrics = MutableStateFlow(AudioHardwareMetrics())
    val hardwareMetrics: StateFlow<AudioHardwareMetrics> = _hardwareMetrics.asStateFlow()

    /** Current Android media stream volume (`current` to `max`) for low-volume hints. */
    fun mediaVolumeRatio(): Pair<Int, Int> {
        val cur = runCatching { audioManager.getStreamVolume(AudioManager.STREAM_MUSIC) }.getOrDefault(10)
        val max = runCatching { audioManager.getStreamMaxVolume(AudioManager.STREAM_MUSIC) }.getOrDefault(15)
        return cur to max
    }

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
    private var deviceCallbackRegistered: Boolean = false
    private var mixerThread: Thread? = null

    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            refreshRouteEstimate()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            refreshRouteEstimate()
        }
    }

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
        if (!deviceCallbackRegistered) {
            runCatching {
                audioManager.registerAudioDeviceCallback(deviceCallback, Handler(Looper.getMainLooper()))
                deviceCallbackRegistered = true
            }
        }
        refreshRouteEstimate()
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
     * Atomically replace any currently playing clips and begin playing [frame]
     * immediately without tearing down or racing the mixer loop.
     */
    fun enqueueExclusive(frame: AudioFrame.PlayPcm) {
        if (frame.pcm16Le.size < 4) return
        val sampleCount = frame.pcm16Le.size / 2
        val shorts = ShortArray(sampleCount)
        ByteBuffer.wrap(frame.pcm16Le)
            .order(ByteOrder.LITTLE_ENDIAN)
            .asShortBuffer()
            .get(shorts)

        lock.withLock {
            if (stopped) return
            activeClips.clear()
            flushRequested = false
            activeClips.add(ActiveClip(shorts, currentFrame, frame.label))
            _nowPlayingLabel.value = frame.label
            val durMs = (shorts.size.toLong() * 1000L) / (SAMPLE_RATE * CHANNELS)
            _playbackProgress.value = PlaybackProgress(
                label = frame.label,
                positionMs = 0L,
                durationMs = durMs,
            )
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
        _playbackProgress.value = null
    }

    fun flush() = stopImmediately()

    fun shutdown() {
        if (noisyReceiverRegistered) {
            runCatching { context.unregisterReceiver(noisyReceiver) }
            noisyReceiverRegistered = false
        }
        if (deviceCallbackRegistered) {
            runCatching { audioManager.unregisterAudioDeviceCallback(deviceCallback) }
            deviceCallbackRegistered = false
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
        _playbackProgress.value = null
    }

    private fun runMixerLoop() {
        var track: AudioTrack? = null
        val mixBuf = ShortArray(CHUNK_FRAMES * CHANNELS)
        var silentChunks = 0
        var trackFramesWritten = 0L
        var chunksSinceTimestamp = 0
        var emaLatencyMs: Double? = null
        val audioTimestamp = AudioTimestamp()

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
                    trackFramesWritten = 0L
                    silentChunks = 0
                    continue
                }

                if (isEmpty) {
                    silentChunks += 1
                    if (silentChunks >= IDLE_CHUNKS_BEFORE_RELEASE) {
                        releaseTrackAndFocus(track)
                        track = null
                        trackFramesWritten = 0L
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
                        trackFramesWritten = 0L
                        chunksSinceTimestamp = 0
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
                    val tracked = activeClips.lastOrNull()
                    if (tracked == null) {
                        _nowPlayingLabel.value = null
                        _playbackProgress.value = null
                    } else {
                        val durMs = (tracked.samples.size.toLong() * 1000L) / (SAMPLE_RATE * CHANNELS)
                        val posMs = (tracked.cursorSamples.toLong() * 1000L) / (SAMPLE_RATE * CHANNELS)
                        _playbackProgress.value = PlaybackProgress(
                            label = tracked.label,
                            positionMs = posMs.coerceIn(0L, durMs),
                            durationMs = durMs,
                        )
                    }
                }

                val activeTrack = track ?: continue
                val written = activeTrack.write(mixBuf, 0, mixBuf.size, AudioTrack.WRITE_BLOCKING)
                if (written < 0) {
                    releaseTrackAndFocus(activeTrack)
                    track = null
                    trackFramesWritten = 0L
                    silentChunks = 0
                } else {
                    trackFramesWritten += (written / CHANNELS).toLong()
                    chunksSinceTimestamp += 1
                    if (chunksSinceTimestamp >= 25) {
                        chunksSinceTimestamp = 0
                        if (activeTrack.getTimestamp(audioTimestamp) && audioTimestamp.framePosition > 0) {
                            val queuedFrames = (trackFramesWritten - audioTimestamp.framePosition).coerceAtLeast(0L)
                            val ageMs = (System.nanoTime() - audioTimestamp.nanoTime) / 1_000_000.0
                            val sampleMs = ageMs + (queuedFrames * 1000.0 / SAMPLE_RATE)
                            if (sampleMs in 5.0..600.0) {
                                val nextEma = emaLatencyMs?.let { it * 0.8 + sampleMs * 0.2 } ?: sampleMs
                                emaLatencyMs = nextEma
                                val cur = _hardwareMetrics.value
                                _hardwareMetrics.value = cur.copy(
                                    measuredLatencyMs = nextEma.roundToLong().coerceIn(5L, 600L),
                                    latencySource = "audio_timestamp",
                                    underrunCount = activeTrack.underrunCount.toLong(),
                                )
                            }
                        }
                    }
                }
            }
        } finally {
            releaseTrackAndFocus(track)
        }
    }

    private fun refreshRouteEstimate() {
        val outputs = runCatching {
            audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
        }.getOrNull().orEmpty()
        val (route, estMs) = when {
            outputs.any { it.type == AudioDeviceInfo.TYPE_USB_DEVICE || it.type == AudioDeviceInfo.TYPE_USB_HEADSET } ->
                "usb_audio" to 24L
            outputs.any { it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET || it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES } ->
                "wired_headset" to 28L
            outputs.any { it.type == AudioDeviceInfo.TYPE_BLE_HEADSET || it.type == AudioDeviceInfo.TYPE_BLE_SPEAKER } ->
                "ble_audio" to 65L
            outputs.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP } ->
                "bluetooth_a2dp" to 185L
            else -> "speaker" to 40L
        }
        val cur = _hardwareMetrics.value
        if (cur.route != route) {
            _hardwareMetrics.value = cur.copy(
                route = route,
                measuredLatencyMs = estMs,
                latencySource = "route_estimate",
            )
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
        _playbackProgress.value = null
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
