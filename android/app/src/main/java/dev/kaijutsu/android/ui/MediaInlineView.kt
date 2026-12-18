package dev.kaijutsu.android.ui

import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Code
import androidx.compose.material.icons.filled.Fullscreen
import androidx.compose.material.icons.filled.MusicNote
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import dev.kaijutsu.android.core.AudioMediaRedirectException
import dev.kaijutsu.android.core.MobileAudioRef
import dev.kaijutsu.android.core.MobileVisual

private val ScorePaperColor = Color(0xFFFAF8F4)

/**
 * Inline renderer for CAS raster images, SVG diagrams, and engraved ABC sheet
 * music inside a transcript block card. Tapping any rendered visual opens
 * [FullscreenMediaDialog] with pinch-to-zoom and pan.
 */
@Composable
fun InlineVisualCard(
    visual: MobileVisual,
    onLoadBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onOpenFullscreen: (MobileVisual) -> Unit,
    onOpenInStand: (() -> Unit)? = null,
    onPlayAudioClip: ((MobileAudioRef) -> Unit)? = null,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    var showRawSource by remember(visual) { mutableStateOf(false) }

    BoxWithConstraints(modifier = modifier.fillMaxWidth()) {
        val targetWidthPx = with(density) {
            maxWidth.toPx().toInt().coerceIn(480, 1920)
        }
        var bitmap by remember(visual, targetWidthPx) { mutableStateOf<Bitmap?>(null) }
        var error by remember(visual, targetWidthPx) { mutableStateOf<String?>(null) }
        var detectedAudioMime by remember(visual, targetWidthPx) { mutableStateOf<String?>(null) }
        var loading by remember(visual, targetWidthPx) { mutableStateOf(true) }

        LaunchedEffect(visual, targetWidthPx) {
            loading = true
            error = null
            detectedAudioMime = null
            val res = onLoadBitmap(visual, targetWidthPx)
            res.onSuccess { bmp ->
                bitmap = bmp
                error = null
            }.onFailure { err ->
                bitmap = null
                if (err is AudioMediaRedirectException) {
                    detectedAudioMime = err.mime
                    error = null
                } else {
                    error = err.message ?: "Failed to load media"
                }
            }
            loading = false
        }

        val audioHash = visual.hash
        if (detectedAudioMime != null && !audioHash.isNullOrBlank()) {
            val label = "Audio clip · ${audioHash.take(8)}"
            AssistChip(
                onClick = { onPlayAudioClip?.invoke(MobileAudioRef(hash = audioHash, label = label)) },
                enabled = onPlayAudioClip != null,
                leadingIcon = {
                    Icon(
                        imageVector = Icons.Default.PlayArrow,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                    )
                },
                label = {
                    Text(
                        text = label,
                        maxLines = 1,
                        softWrap = false,
                    )
                },
            )
            return@BoxWithConstraints
        }

        val isPaper = visual.kind == "abc_score" || visual.kind == "svg"
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = if (isPaper) ScorePaperColor else MaterialTheme.colorScheme.surfaceContainerHighest,
            tonalElevation = 1.dp,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(modifier = Modifier.padding(8.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = visual.displayTitle,
                        style = MaterialTheme.typography.labelMedium,
                        fontWeight = FontWeight.SemiBold,
                        color = if (isPaper) Color(0xFF222222) else MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        if (visual.kind == "abc_score" && onOpenInStand != null) {
                            IconButton(
                                onClick = onOpenInStand,
                                modifier = Modifier.size(32.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.MusicNote,
                                    contentDescription = "Open on Music Stand",
                                    tint = Color(0xFF222222),
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }
                        if (visual.kind == "abc_score" && !visual.source.isNullOrBlank()) {
                            IconButton(
                                onClick = { showRawSource = !showRawSource },
                                modifier = Modifier.size(32.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.Code,
                                    contentDescription = if (showRawSource) "Hide ABC source" else "Show ABC source",
                                    tint = Color(0xFF444444),
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }
                        if (bitmap != null) {
                            IconButton(
                                onClick = { onOpenFullscreen(visual) },
                                modifier = Modifier.size(32.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.Fullscreen,
                                    contentDescription = "Open fullscreen",
                                    tint = if (isPaper) Color(0xFF333333) else MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.size(20.dp),
                                )
                            }
                        }
                    }
                }

                when {
                    loading -> {
                        Spacer(Modifier.height(6.dp))
                        LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                    }
                    error != null -> {
                        Spacer(Modifier.height(4.dp))
                        Text(
                            text = error ?: "Unable to render media",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    bitmap != null -> {
                        val bmp = bitmap!!
                        Spacer(Modifier.height(4.dp))
                        Image(
                            bitmap = bmp.asImageBitmap(),
                            contentDescription = visual.displayTitle,
                            contentScale = ContentScale.FillWidth,
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 64.dp, max = 520.dp)
                                .clip(RoundedCornerShape(6.dp))
                                .clickable { onOpenFullscreen(visual) },
                        )
                    }
                }

                if (showRawSource && !visual.source.isNullOrBlank()) {
                    Spacer(Modifier.height(8.dp))
                    Surface(
                        shape = RoundedCornerShape(6.dp),
                        color = Color(0xFFEFECE6),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            text = visual.source,
                            style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace,
                            color = Color(0xFF1F1F1F),
                            modifier = Modifier.padding(8.dp),
                        )
                    }
                }
            }
        }
    }
}

/**
 * Fullscreen pinch-to-zoom & pan viewer for CAS images, SVGs, and ABC sheet
 * music (renders scores at high resolution for piano-stand readability).
 */
@Composable
fun FullscreenMediaDialog(
    visual: MobileVisual,
    onLoadBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onDismiss: () -> Unit,
) {
    var bitmap by remember(visual) { mutableStateOf<Bitmap?>(null) }
    var error by remember(visual) { mutableStateOf<String?>(null) }
    var scale by remember(visual) { mutableFloatStateOf(1f) }
    var offset by remember(visual) { mutableStateOf(Offset.Zero) }

    LaunchedEffect(visual) {
        val hiResWidth = if (visual.kind == "abc_score" || visual.kind == "svg") 2080 else 1920
        onLoadBitmap(visual, hiResWidth)
            .onSuccess { bitmap = it }
            .onFailure { error = it.message ?: "Failed to load media" }
    }

    val isPaper = visual.kind == "abc_score" || visual.kind == "svg"
    val bgColor = if (isPaper) ScorePaperColor else Color(0xFF101216)
    val fgColor = if (isPaper) Color(0xFF1A1A1A) else Color.White

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Surface(
            color = bgColor,
            modifier = Modifier.fillMaxSize(),
        ) {
            Column(modifier = Modifier.fillMaxSize()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = visual.displayTitle,
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = FontWeight.SemiBold,
                        color = fgColor,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        if (scale > 1.05f || offset != Offset.Zero) {
                            TextButton(
                                onClick = {
                                    scale = 1f
                                    offset = Offset.Zero
                                },
                            ) {
                                Text("${(scale * 100).toInt()}% · Reset", color = fgColor)
                            }
                        }
                        IconButton(onClick = onDismiss) {
                            Icon(
                                imageVector = Icons.Default.Close,
                                contentDescription = "Close viewer",
                                tint = fgColor,
                            )
                        }
                    }
                }

                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .background(bgColor)
                        .pointerInput(visual) {
                            detectTapGestures(
                                onDoubleTap = {
                                    if (scale > 1.2f) {
                                        scale = 1f
                                        offset = Offset.Zero
                                    } else {
                                        scale = 2.2f
                                    }
                                },
                            )
                        }
                        .pointerInput(visual) {
                            detectTransformGestures { _, pan, zoom, _ ->
                                val newScale = (scale * zoom).coerceIn(1f, 5f)
                                scale = newScale
                                offset = if (newScale <= 1.01f) {
                                    Offset.Zero
                                } else {
                                    offset + pan
                                }
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    when {
                        error != null -> {
                            Text(
                                text = error ?: "Unable to load media",
                                color = MaterialTheme.colorScheme.error,
                                modifier = Modifier.padding(24.dp),
                            )
                        }
                        bitmap == null -> {
                            Column(
                                horizontalAlignment = Alignment.CenterHorizontally,
                                modifier = Modifier.padding(24.dp),
                            ) {
                                LinearProgressIndicator(modifier = Modifier.width(200.dp))
                                Spacer(Modifier.height(12.dp))
                                Text("Rendering…", color = fgColor.copy(alpha = 0.7f))
                            }
                        }
                        else -> {
                            Image(
                                bitmap = bitmap!!.asImageBitmap(),
                                contentDescription = visual.displayTitle,
                                contentScale = ContentScale.Fit,
                                modifier = Modifier
                                    .fillMaxSize()
                                    .padding(12.dp)
                                    .graphicsLayer(
                                        scaleX = scale,
                                        scaleY = scale,
                                        translationX = offset.x,
                                        translationY = offset.y,
                                    ),
                            )
                        }
                    }
                }
            }
        }
    }
}
