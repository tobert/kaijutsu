package dev.kaijutsu.android

import dev.kaijutsu.android.core.AudioFrame
import dev.kaijutsu.android.core.AudioFrameParser
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.nio.ByteOrder

class AudioFrameParserTest {
    @Test
    fun parsesPlayPcmFrameMatchingRustLayout() {
        val label = "Audio · 2.40 s".toByteArray(Charsets.UTF_8)
        val pcm = byteArrayOf(0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08)
        val buf = ByteBuffer.allocate(17 + label.size + pcm.size).order(ByteOrder.BIG_ENDIAN)
        buf.put(AudioFrameParser.TAG_PLAY_PCM)
        buf.putLong(42L)
        buf.putInt(48_000)
        buf.putShort(2)
        buf.putShort(label.size.toShort())
        buf.put(label)
        buf.put(pcm)

        val parsed = AudioFrameParser.parse(buf.array())
        assertTrue(parsed is AudioFrame.PlayPcm)
        val play = parsed as AudioFrame.PlayPcm
        assertEquals(42L, play.delayMs)
        assertEquals(48_000, play.sampleRate)
        assertEquals(2, play.channels)
        assertEquals("Audio · 2.40 s", play.label)
        assertArrayEquals(pcm, play.pcm16Le)
    }

    @Test
    fun parsesFlushAndErrorFrames() {
        assertEquals(AudioFrame.Flush, AudioFrameParser.parse(byteArrayOf(AudioFrameParser.TAG_FLUSH)))

        val errBytes = byteArrayOf(AudioFrameParser.TAG_ERROR) + "not found".toByteArray(Charsets.UTF_8)
        assertEquals(AudioFrame.Error("not found"), AudioFrameParser.parse(errBytes))
    }

    @Test
    fun rejectsTruncatedFramesCleanly() {
        val truncated = AudioFrameParser.parse(byteArrayOf(AudioFrameParser.TAG_PLAY_PCM, 0, 1))
        assertTrue(truncated is AudioFrame.Error)
    }
}
