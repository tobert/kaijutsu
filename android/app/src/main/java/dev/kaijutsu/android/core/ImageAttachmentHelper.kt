package dev.kaijutsu.android.core

import android.content.Context
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.net.Uri
import android.provider.OpenableColumns
import java.io.ByteArrayOutputStream
import kotlin.math.max
import kotlin.math.roundToInt

const val DEFAULT_IMAGE_MAX_EDGE_PX: Int = 1600
const val DEFAULT_IMAGE_JPEG_QUALITY: Int = 85
private const val PREVIEW_MAX_EDGE_PX: Int = 320

/** Locally selected image downscaled to a bounded JPEG in RAM (EXIF stripped). */
data class StagedImage(
    val jpegBytes: ByteArray,
    val width: Int,
    val height: Int,
    val previewBitmap: Bitmap,
    val sourceLabel: String,
) {
    val sizeLabel: String
        get() = formatByteSize(jpegBytes.size)
}

data class ImageAttachmentState(
    val staged: StagedImage? = null,
    val uploadingLabel: String? = null,
)

/**
 * Pure image scaling helpers kept free of Android framework types so they run
 * in host JUnit tests.
 */
object ImageScaleMath {
    /**
     * Compute target `(width, height)` preserving aspect ratio so the longer
     * edge does not exceed [maxEdgePx]. Never upscales small images.
     */
    fun computeScaledDimensions(srcWidth: Int, srcHeight: Int, maxEdgePx: Int = DEFAULT_IMAGE_MAX_EDGE_PX): Pair<Int, Int> {
        require(srcWidth > 0 && srcHeight > 0 && maxEdgePx > 0) {
            "dimensions and maxEdgePx must be positive"
        }
        val longest = max(srcWidth, srcHeight)
        if (longest <= maxEdgePx) return srcWidth to srcHeight
        val scale = maxEdgePx.toDouble() / longest.toDouble()
        val dstW = (srcWidth * scale).roundToInt().coerceAtLeast(1)
        val dstH = (srcHeight * scale).roundToInt().coerceAtLeast(1)
        return dstW to dstH
    }

    /**
     * Power-of-two `BitmapFactory.Options.inSampleSize` so huge camera photos
     * are subsampled during decode without allocating a full-res bitmap.
     */
    fun computeInSampleSize(srcWidth: Int, srcHeight: Int, maxEdgePx: Int = DEFAULT_IMAGE_MAX_EDGE_PX): Int {
        if (srcWidth <= 0 || srcHeight <= 0 || maxEdgePx <= 0) return 1
        var sample = 1
        var w = srcWidth
        var h = srcHeight
        while (max(w / 2, h / 2) >= maxEdgePx) {
            w /= 2
            h /= 2
            sample *= 2
        }
        return sample
    }
}

fun formatByteSize(bytes: Int): String = when {
    bytes >= 1024 * 1024 -> "%.1f MB".format(bytes / (1024.0 * 1024.0))
    bytes >= 1024 -> "${(bytes + 512) / 1024} KB"
    else -> "$bytes B"
}

/**
 * Load an image from a gallery [Uri] via [ImageDecoder] (single open; handles
 * JPEG, PNG, WebP, GIF, HEIC/HEIF, AVIF, Ultra HDR, and EXIF orientation
 * automatically), downscale to at most [maxEdgePx] on the longest edge, and
 * re-encode to JPEG (stripping EXIF and GPS metadata). Everything stays in RAM.
 */
fun loadAndDownscaleImage(
    context: Context,
    uri: Uri,
    maxEdgePx: Int = DEFAULT_IMAGE_MAX_EDGE_PX,
    jpegQuality: Int = DEFAULT_IMAGE_JPEG_QUALITY,
): Result<StagedImage> = runCatching {
    val resolver = context.contentResolver
    val source = ImageDecoder.createSource(resolver, uri)

    val scaled = ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
        decoder.isMutableRequired = false
        val srcW = info.size.width
        val srcH = info.size.height
        if (srcW > 0 && srcH > 0) {
            val (targetW, targetH) = ImageScaleMath.computeScaledDimensions(srcW, srcH, maxEdgePx)
            decoder.setTargetSize(targetW, targetH)
        }
    }

    val targetW = scaled.width
    val targetH = scaled.height

    val jpegBytes = ByteArrayOutputStream().use { out ->
        if (!scaled.compress(Bitmap.CompressFormat.JPEG, jpegQuality, out)) {
            error("JPEG compression failed")
        }
        out.toByteArray()
    }

    val (thumbW, thumbH) = ImageScaleMath.computeScaledDimensions(targetW, targetH, PREVIEW_MAX_EDGE_PX)
    val preview = if (thumbW == targetW && thumbH == targetH) {
        scaled
    } else {
        Bitmap.createScaledBitmap(scaled, thumbW, thumbH, true).also {
            if (it !== scaled) scaled.recycle()
        }
    }

    val label = resolveDisplayName(context, uri) ?: "Photo"
    StagedImage(
        jpegBytes = jpegBytes,
        width = targetW,
        height = targetH,
        previewBitmap = preview,
        sourceLabel = label,
    )
}

private fun resolveDisplayName(context: Context, uri: Uri): String? = runCatching {
    context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
        if (cursor.moveToFirst()) cursor.getString(0) else null
    }
}.getOrNull()
