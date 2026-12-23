package dev.kaijutsu.android.core

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Matrix
import android.media.ExifInterface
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
 * Load an image from a gallery [Uri], honor EXIF orientation, downscale to at
 * most [maxEdgePx] on the longest edge, and re-encode to JPEG (stripping EXIF
 * and GPS metadata). Everything stays strictly in RAM.
 */
fun loadAndDownscaleImage(
    context: Context,
    uri: Uri,
    maxEdgePx: Int = DEFAULT_IMAGE_MAX_EDGE_PX,
    jpegQuality: Int = DEFAULT_IMAGE_JPEG_QUALITY,
): Result<StagedImage> = runCatching {
    val resolver = context.contentResolver

    // 1. Probe bounds without allocating pixels.
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    resolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, bounds) }
        ?: error("Unable to open selected image")
    val rawW = bounds.outWidth
    val rawH = bounds.outHeight
    if (rawW <= 0 || rawH <= 0) error("Selected file is not a readable image")

    // 2. Read EXIF orientation before re-encoding strips all metadata.
    val orientation = runCatching {
        resolver.openInputStream(uri)?.use {
            ExifInterface(it).getAttributeInt(
                ExifInterface.TAG_ORIENTATION,
                ExifInterface.ORIENTATION_NORMAL,
            )
        } ?: ExifInterface.ORIENTATION_NORMAL
    }.getOrDefault(ExifInterface.ORIENTATION_NORMAL)

    // 3. Subsampled decode.
    val decodeOpts = BitmapFactory.Options().apply {
        inSampleSize = ImageScaleMath.computeInSampleSize(rawW, rawH, maxEdgePx)
    }
    val decoded = resolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, decodeOpts) }
        ?: error("Failed to decode selected image")

    // 4. Apply EXIF rotation/flip if needed.
    val oriented = applyExifOrientation(decoded, orientation)
    if (oriented !== decoded) decoded.recycle()

    // 5. Final exact scale-down to maxEdgePx.
    val (targetW, targetH) = ImageScaleMath.computeScaledDimensions(oriented.width, oriented.height, maxEdgePx)
    val scaled = if (targetW == oriented.width && targetH == oriented.height) {
        oriented
    } else {
        Bitmap.createScaledBitmap(oriented, targetW, targetH, true).also {
            if (it !== oriented) oriented.recycle()
        }
    }

    // 6. Compress to JPEG (strips EXIF/GPS tags) and keep a small thumbnail for Compose.
    val jpegBytes = ByteArrayOutputStream().use { out ->
        if (!scaled.compress(Bitmap.CompressFormat.JPEG, jpegQuality, out)) {
            error("JPEG compression failed")
        }
        out.toByteArray()
    }
    val (thumbW, thumbH) = ImageScaleMath.computeScaledDimensions(scaled.width, scaled.height, PREVIEW_MAX_EDGE_PX)
    val preview = if (thumbW == scaled.width && thumbH == scaled.height) {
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

private fun applyExifOrientation(bitmap: Bitmap, orientation: Int): Bitmap {
    val matrix = Matrix()
    when (orientation) {
        ExifInterface.ORIENTATION_ROTATE_90 -> matrix.postRotate(90f)
        ExifInterface.ORIENTATION_ROTATE_180 -> matrix.postRotate(180f)
        ExifInterface.ORIENTATION_ROTATE_270 -> matrix.postRotate(270f)
        ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> matrix.postScale(-1f, 1f)
        ExifInterface.ORIENTATION_FLIP_VERTICAL -> matrix.postScale(1f, -1f)
        ExifInterface.ORIENTATION_TRANSPOSE -> {
            matrix.postRotate(90f)
            matrix.postScale(-1f, 1f)
        }
        ExifInterface.ORIENTATION_TRANSVERSE -> {
            matrix.postRotate(270f)
            matrix.postScale(-1f, 1f)
        }
        else -> return bitmap
    }
    return Bitmap.createBitmap(bitmap, 0, 0, bitmap.width, bitmap.height, matrix, true)
}

private fun resolveDisplayName(context: Context, uri: Uri): String? = runCatching {
    context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
        if (cursor.moveToFirst()) cursor.getString(0) else null
    }
}.getOrNull()
