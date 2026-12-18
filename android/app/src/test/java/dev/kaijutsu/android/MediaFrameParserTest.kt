package dev.kaijutsu.android

import dev.kaijutsu.android.core.MediaFrame
import dev.kaijutsu.android.core.MediaFrameParser
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class MediaFrameParserTest {
    @Test
    fun parsesMediaBytesAndErrorFrames() {
        val pngMagic = byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47)
        val okFrame = byteArrayOf(MediaFrameParser.TAG_BYTES) + pngMagic
        val parsed = MediaFrameParser.parse(okFrame)
        assertTrue(parsed is MediaFrame.Bytes)
        assertArrayEquals(pngMagic, (parsed as MediaFrame.Bytes).data)

        val errFrame = byteArrayOf(MediaFrameParser.TAG_ERROR) + "svg invalid".toByteArray(Charsets.UTF_8)
        assertEquals(MediaFrame.Error("svg invalid"), MediaFrameParser.parse(errFrame))
        assertTrue(MediaFrameParser.parse(byteArrayOf()) is MediaFrame.Error)
    }
}
