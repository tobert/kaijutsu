package dev.kaijutsu.android.speech

import dev.kaijutsu.android.core.MediaFrame
import dev.kaijutsu.android.core.MediaFrameParser
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.nio.ByteOrder

class AudioClipRecorderTest {
    @Test
    fun encodesCanonical16kHzMonoWavHeaderAndSamples() {
        val samples = ShortArray(1600) { i -> ((i % 40) * 500 - 10_000).toShort() }
        val wav = WavClipCodec.encodePcm16MonoWav(samples, sampleRate = 16_000)

        assertEquals(44 + samples.size * 2, wav.size)
        assertEquals("RIFF", String(wav, 0, 4, Charsets.US_ASCII))
        assertEquals("WAVE", String(wav, 8, 4, Charsets.US_ASCII))
        assertEquals("fmt ", String(wav, 12, 4, Charsets.US_ASCII))
        assertEquals("data", String(wav, 36, 4, Charsets.US_ASCII))

        val bb = ByteBuffer.wrap(wav).order(ByteOrder.LITTLE_ENDIAN)
        assertEquals(36 + samples.size * 2, bb.getInt(4))
        assertEquals(1.toShort(), bb.getShort(20)) // PCM
        assertEquals(1.toShort(), bb.getShort(22)) // mono
        assertEquals(16_000, bb.getInt(24))
        assertEquals(16.toShort(), bb.getShort(34)) // 16-bit
        assertEquals(samples.size * 2, bb.getInt(40))
        assertEquals(samples[0], bb.getShort(44))
        assertEquals(samples.last(), bb.getShort(44 + (samples.size - 1) * 2))
    }

    @Test
    fun formatsDurationsAndUpsamplesPreviewTo48kHzStereo() {
        assertEquals("0.5s", WavClipCodec.formatDuration(500L))
        assertEquals("4.2s", WavClipCodec.formatDuration(4_210L))
        assertEquals("1:00", WavClipCodec.formatDuration(60_000L))

        val mono = ShortArray(1_600) { 12_000 } // 100 ms @ 16 kHz
        val clip = RecordedAudioClip(
            wavBytes = WavClipCodec.encodePcm16MonoWav(mono, 16_000),
            pcm16Mono = mono,
            sampleRate = 16_000,
            durationMs = WavClipCodec.durationMsForSamples(mono.size, 16_000),
        )
        assertEquals(100L, clip.durationMs)

        val preview = WavClipCodec.buildLocalPreviewFrame(clip)
        assertEquals(48_000, preview.sampleRate)
        assertEquals(2, preview.channels)
        // 100 ms @ 48 kHz = 4800 frames * 4 bytes/frame
        assertEquals(4_800 * 4, preview.pcm16Le.size)

        val peak = WavClipCodec.peakLevel(mono, mono.size)
        assertTrue(peak > 0.35f && peak < 0.40f)
    }

    @Test
    fun mediaFrameParserRecognizesAudioRedirectTag() {
        val raw = byteArrayOf(MediaFrameParser.TAG_AUDIO) + "audio/wav".toByteArray(Charsets.UTF_8)
        val parsed = MediaFrameParser.parse(raw)
        assertEquals(MediaFrame.Audio("audio/wav"), parsed)
    }
}
