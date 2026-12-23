package dev.kaijutsu.android.core

import org.junit.Assert.assertEquals
import org.junit.Test

class ImageAttachmentHelperTest {
    @Test
    fun scaledDimensionsLeaveSmallImagesUntouched() {
        assertEquals(800 to 600, ImageScaleMath.computeScaledDimensions(800, 600, 1600))
        assertEquals(1600 to 1200, ImageScaleMath.computeScaledDimensions(1600, 1200, 1600))
    }

    @Test
    fun scaledDimensionsShrinkLongestEdgePreservingAspect() {
        assertEquals(1600 to 1200, ImageScaleMath.computeScaledDimensions(4000, 3000, 1600))
        assertEquals(1200 to 1600, ImageScaleMath.computeScaledDimensions(3000, 4000, 1600))
    }

    @Test
    fun inSampleSizeChoosesPowerOfTwo() {
        assertEquals(1, ImageScaleMath.computeInSampleSize(1600, 1200, 1600))
        assertEquals(1, ImageScaleMath.computeInSampleSize(3000, 2000, 1600))
        assertEquals(2, ImageScaleMath.computeInSampleSize(4000, 3000, 1600))
        assertEquals(4, ImageScaleMath.computeInSampleSize(8192, 6144, 1600))
    }

    @Test
    fun formatByteSizeReadable() {
        assertEquals("512 B", formatByteSize(512))
        assertEquals("284 KB", formatByteSize(284 * 1024))
        assertEquals("1.5 MB", formatByteSize((1.5 * 1024 * 1024).toInt()))
    }
}
