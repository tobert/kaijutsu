package dev.kaijutsu.android.core

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.security.MessageDigest

/**
 * Decoded binary media frame from `NativeBridge.fetchCasMedia`,
 * `renderSvgPng`, or `renderAbcPng`.
 */
sealed class MediaFrame {
    data class Bytes(val data: ByteArray) : MediaFrame()
    data class Audio(val mime: String) : MediaFrame()
    data class Error(val message: String) : MediaFrame()
}

/**
 * Thrown by [MediaBitmapCache.loadVisual] when a `ContentType::Media` CAS hash
 * resolves to an audio blob (e.g. `audio/wav`) rather than a raster image, so
 * the card can switch seamlessly to an audio playback chip.
 */
class AudioMediaRedirectException(val mime: String) : Exception("Audio clip ($mime)")

object MediaFrameParser {
    const val TAG_ERROR: Byte = 0
    const val TAG_BYTES: Byte = 1
    const val TAG_AUDIO: Byte = 2

    fun parse(bytes: ByteArray): MediaFrame {
        if (bytes.isEmpty()) return MediaFrame.Error("empty media frame")
        return when (bytes[0]) {
            TAG_BYTES -> {
                if (bytes.size <= 1) {
                    MediaFrame.Error("empty media payload")
                } else {
                    MediaFrame.Bytes(bytes.copyOfRange(1, bytes.size))
                }
            }
            TAG_AUDIO -> {
                val mime = if (bytes.size > 1) {
                    String(bytes, 1, bytes.size - 1, Charsets.UTF_8)
                } else {
                    "audio/wav"
                }
                MediaFrame.Audio(mime)
            }
            TAG_ERROR -> {
                val msg = if (bytes.size > 1) {
                    String(bytes, 1, bytes.size - 1, Charsets.UTF_8)
                } else {
                    "unknown native media error"
                }
                MediaFrame.Error(msg)
            }
            else -> MediaFrame.Error("unknown media frame tag ${bytes[0]}")
        }
    }
}

/**
 * Bounded in-memory LRU cache of decoded Android [Bitmap]s for CAS images,
 * rasterized SVGs, and engraved ABC scores so LazyColumn scrolling stays smooth
 * without redundant SFTP or rasterization work.
 */
class MediaBitmapCache(maxSizeKb: Int = 24 * 1024) {
    private val json = Json { ignoreUnknownKeys = true }
    private val cache = object : LruCache<String, Bitmap>(maxSizeKb) {
        override fun sizeOf(key: String, value: Bitmap): Int {
            return (value.allocationByteCount / 1024).coerceAtLeast(1)
        }
    }

    fun clear() {
        cache.evictAll()
    }

    suspend fun loadVisual(
        visual: MobileVisual,
        targetWidthPx: Int,
        sessionHandleProvider: () -> Long,
    ): Result<Bitmap> {
        val bucketWidth = bucketWidth(targetWidthPx)
        val key = cacheKey(visual, bucketWidth)
        cache.get(key)?.let { return Result.success(it) }

        if (!NativeBridge.isLoaded) {
            return Result.failure(IllegalStateException("native core not loaded"))
        }

        return withContext(Dispatchers.IO) {
            cache.get(key)?.let { return@withContext Result.success(it) }
            val rawFrame = when (visual.kind) {
                "cas_image" -> {
                    val hash = visual.hash ?: return@withContext Result.failure(
                        IllegalArgumentException("missing image CAS hash"),
                    )
                    val handle = sessionHandleProvider()
                    if (handle == 0L) {
                        return@withContext Result.failure(IllegalStateException("not connected"))
                    }
                    NativeBridge.fetchCasMedia(handle, hash)
                }
                "svg" -> {
                    val svg = visual.svg ?: return@withContext Result.failure(
                        IllegalArgumentException("missing SVG content"),
                    )
                    NativeBridge.renderSvgPng(svg, bucketWidth, true)
                }
                "abc_score" -> {
                    val src = visual.source ?: return@withContext Result.failure(
                        IllegalArgumentException("missing ABC source"),
                    )
                    NativeBridge.renderAbcPng(src, bucketWidth)
                }
                else -> return@withContext Result.failure(
                    IllegalArgumentException("unsupported visual kind: ${visual.kind}"),
                )
            }

            when (val parsed = MediaFrameParser.parse(rawFrame)) {
                is MediaFrame.Error -> Result.failure(IllegalStateException(parsed.message))
                is MediaFrame.Audio -> Result.failure(AudioMediaRedirectException(parsed.mime))
                is MediaFrame.Bytes -> {
                    val bmp = BitmapFactory.decodeByteArray(parsed.data, 0, parsed.data.size)
                        ?: return@withContext Result.failure(
                            IllegalStateException("Android BitmapFactory could not decode image"),
                        )
                    cache.put(key, bmp)
                    Result.success(bmp)
                }
            }
        }
    }

    suspend fun measureAbcSystems(
        abcSource: String,
        targetWidthPx: Int,
        staffScalePct: Int,
        voiceFilter: String? = null,
    ): Result<AbcLayoutManifest> {
        if (!NativeBridge.isLoaded) {
            return Result.failure(IllegalStateException("native core not loaded"))
        }
        val bucketWidth = bucketWidth(targetWidthPx)
        val clampedScale = staffScalePct.coerceIn(70, 160)
        val filter = voiceFilter?.trim().orEmpty()
        return withContext(Dispatchers.IO) {
            val raw = NativeBridge.measureAbcSystems(abcSource, bucketWidth, clampedScale, filter)
            val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                ?: return@withContext Result.failure(IllegalStateException("invalid manifest reply"))
            if (root["ok"]?.jsonPrimitive?.content == "true") {
                runCatching {
                    json.decodeFromString<AbcLayoutManifest>(root["data"].toString())
                }
            } else {
                Result.failure(
                    IllegalStateException(
                        root["error"]?.jsonPrimitive?.content ?: "ABC measure failed",
                    ),
                )
            }
        }
    }

    suspend fun loadAbcSystemBitmap(
        abcSource: String,
        systemIndex: Int,
        targetWidthPx: Int,
        staffScalePct: Int,
        voiceFilter: String? = null,
    ): Result<Bitmap> {
        val bucketWidth = bucketWidth(targetWidthPx)
        val clampedScale = staffScalePct.coerceIn(70, 160)
        val filter = voiceFilter?.trim().orEmpty()
        val key = "abc-sys:${sha1Hex(abcSource)}:$filter:$systemIndex@${bucketWidth}x$clampedScale"
        cache.get(key)?.let { return Result.success(it) }
        if (!NativeBridge.isLoaded) {
            return Result.failure(IllegalStateException("native core not loaded"))
        }
        return withContext(Dispatchers.IO) {
            cache.get(key)?.let { return@withContext Result.success(it) }
            val rawFrame = NativeBridge.renderAbcSystemPng(abcSource, systemIndex, bucketWidth, clampedScale, filter)
            when (val parsed = MediaFrameParser.parse(rawFrame)) {
                is MediaFrame.Error -> Result.failure(IllegalStateException(parsed.message))
                is MediaFrame.Audio -> Result.failure(AudioMediaRedirectException(parsed.mime))
                is MediaFrame.Bytes -> {
                    val bmp = BitmapFactory.decodeByteArray(parsed.data, 0, parsed.data.size)
                        ?: return@withContext Result.failure(
                            IllegalStateException("Android BitmapFactory could not decode system PNG"),
                        )
                    cache.put(key, bmp)
                    Result.success(bmp)
                }
            }
        }
    }

    private fun bucketWidth(px: Int): Int {
        // Bucket widths to 160 px increments so minor layout jitter hits cache.
        val clamped = px.coerceIn(480, 2240)
        return ((clamped + 159) / 160) * 160
    }

    private fun cacheKey(visual: MobileVisual, bucketWidth: Int): String = when (visual.kind) {
        "cas_image" -> "cas:${visual.hash.orEmpty()}"
        "svg" -> "svg:${sha1Hex(visual.svg.orEmpty())}@$bucketWidth"
        "abc_score" -> "abc:${sha1Hex(visual.source.orEmpty())}@$bucketWidth"
        else -> "other:${visual.hashCode()}@$bucketWidth"
    }

    private fun sha1Hex(text: String): String {
        val digest = MessageDigest.getInstance("SHA-1").digest(text.toByteArray(Charsets.UTF_8))
        return digest.joinToString("") { "%02x".format(it) }
    }
}
