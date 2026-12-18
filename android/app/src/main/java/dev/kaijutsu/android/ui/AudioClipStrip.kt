package dev.kaijutsu.android.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.AttachFile
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.FiberManualRecord
import androidx.compose.material.icons.filled.GraphicEq
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.speech.ClipCaptureState
import dev.kaijutsu.android.speech.ClipSpectrum
import dev.kaijutsu.android.speech.PlaybackProgress
import dev.kaijutsu.android.speech.WavClipCodec
import kotlin.math.roundToInt

private val SpecBg = Color(0xFF12151C)
private val SpecGrid = Color(0x26FFFFFF)
private val SpecSilent = Color(0xFF141824)
private val SpecQuiet = Color(0xFF1D6E82)
private val SpecMid = Color(0xFF33C48D)
private val SpecWarm = Color(0xFFF0B941)
private val SpecHot = Color(0xFFFF4D3D)
private val PlayheadColor = Color(0xFFFFF3C4)

/**
 * Compact, high-visibility strip for the explicit **Record Clip** flow, shared
 * by [ChatScreen] and [StandScreen].
 *
 * Enforces *Within earshot* visibility and keeps recording, saving to kernel,
 * and sharing with a model distinct:
 * - **Recording:** live dB level timeline + elapsed timer + explicit **Stop**.
 * - **Staged:** inline log-frequency STFT spectral timeline with live moving
 *   playhead, peak dBFS health indicator (`Silent` / `Quiet` / `Peak -XX dB`),
 *   destination context + provider label, local **Play / Stop** preview,
 *   **Discard**, **Save** (CAS + `Role::Asset` block only, no model turn), and
 *   **Send** (attach + trigger turn with optional draft note).
 */
@Composable
fun AudioClipStrip(
    clipState: ClipCaptureState,
    destinationLabel: String,
    hasCaption: Boolean,
    previewProgress: PlaybackProgress?,
    mediaVolumeWarning: String?,
    onStopRecording: () -> Unit,
    onTogglePreview: () -> Unit,
    onToggleAutoLevel: () -> Unit,
    onDiscardClip: () -> Unit,
    onSaveClipOnly: () -> Unit,
    onSendClip: () -> Unit,
    modifier: Modifier = Modifier,
) {
    when (clipState) {
        ClipCaptureState.Idle -> Unit

        is ClipCaptureState.Recording -> {
            val dbLabel = when {
                clipState.peakDbfs < -55f -> "Silent"
                clipState.peakDbfs < -24f -> "Quiet (${clipState.peakDbfs.roundToInt()} dB)"
                else -> "${clipState.peakDbfs.roundToInt()} dB"
            }
            Surface(
                shape = RoundedCornerShape(12.dp),
                color = MaterialTheme.colorScheme.errorContainer,
                tonalElevation = 2.dp,
                modifier = modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Default.FiberManualRecord,
                            contentDescription = "Recording clip",
                            tint = MaterialTheme.colorScheme.error,
                            modifier = Modifier.size(16.dp),
                        )
                        Text(
                            text = "Rec · ${WavClipCodec.formatDuration(clipState.elapsedMs)} / 1:00",
                            style = MaterialTheme.typography.labelLarge,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onErrorContainer,
                            maxLines = 1,
                        )
                        Text(
                            text = dbLabel,
                            style = MaterialTheme.typography.labelSmall,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onErrorContainer.copy(alpha = 0.85f),
                            maxLines = 1,
                            modifier = Modifier.weight(1f),
                        )
                        Button(
                            onClick = onStopRecording,
                            colors = ButtonDefaults.buttonColors(
                                containerColor = MaterialTheme.colorScheme.error,
                            ),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("Stop")
                        }
                    }
                    LiveLevelTimeline(
                        levels = clipState.recentLevels,
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(34.dp),
                    )
                }
            }
        }

        is ClipCaptureState.Staged -> {
            val clip = clipState.clip
            val spec = clip.activeSpectrum
            val dur = WavClipCodec.formatDuration(clip.durationMs)
            val kb = (clip.sizeBytes + 1023) / 1024
            val isPreviewPlaying = previewProgress != null && previewProgress.label == WavClipCodec.PREVIEW_LABEL
            val signalBadge = when {
                spec.isSilent -> "No signal (${spec.peakDbfs.roundToInt()} dB)"
                spec.isQuiet -> "Quiet (${spec.peakDbfs.roundToInt()} dB)"
                else -> "Peak ${spec.peakDbfs.roundToInt()} dB"
            }
            val signalColor = when {
                spec.isSilent -> MaterialTheme.colorScheme.error
                spec.isQuiet -> Color(0xFFB86B00)
                else -> MaterialTheme.colorScheme.onSecondaryContainer.copy(alpha = 0.8f)
            }
            val levelChipText = if (clip.useAutoLevel) {
                if (clip.autoLevelGainDb >= 1f) {
                    "Auto +${clip.autoLevelGainDb.roundToInt()} dB"
                } else {
                    "Auto"
                }
            } else {
                "Raw"
            }

            Surface(
                shape = RoundedCornerShape(12.dp),
                color = MaterialTheme.colorScheme.secondaryContainer,
                tonalElevation = 2.dp,
                modifier = modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 10.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    // Top metadata row: duration, signal health, and explicit destination/provider.
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Default.GraphicEq,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.onSecondaryContainer,
                            modifier = Modifier.size(16.dp),
                        )
                        Text(
                            text = "Clip · $dur · ${kb} KB",
                            style = MaterialTheme.typography.labelLarge,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onSecondaryContainer,
                            maxLines = 1,
                        )
                        Text(
                            text = signalBadge,
                            style = MaterialTheme.typography.labelSmall,
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.SemiBold,
                            color = signalColor,
                            maxLines = 1,
                        )
                        Spacer(Modifier.weight(1f))
                        if (destinationLabel.isNotBlank()) {
                            Text(
                                text = "→ $destinationLabel",
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSecondaryContainer.copy(alpha = 0.85f),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }

                    // Inline spectral timeline + live moving playhead (tap to toggle preview).
                    val activePreview = previewProgress?.takeIf { it.label == WavClipCodec.PREVIEW_LABEL }
                    SpectralTimeline(
                        spectrum = spec,
                        durationMs = clip.durationMs,
                        playheadFraction = activePreview?.fraction,
                        positionMs = activePreview?.positionMs,
                        onClick = onTogglePreview,
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(54.dp),
                    )

                    // Optional hint line (media volume low or draft note status).
                    val hint = buildList {
                        if (!mediaVolumeWarning.isNullOrBlank()) add(mediaVolumeWarning)
                        if (hasCaption) add("Sends with draft note")
                    }.joinToString(" · ")
                    if (hint.isNotBlank()) {
                        Text(
                            text = hint,
                            style = MaterialTheme.typography.labelSmall,
                            color = if (!mediaVolumeWarning.isNullOrBlank()) {
                                MaterialTheme.colorScheme.error
                            } else {
                                MaterialTheme.colorScheme.onSecondaryContainer.copy(alpha = 0.8f)
                            },
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }

                    // Controls: Play/Stop | Auto/Raw | Discard | Save (attach only) | Send (triggers turn).
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        FilledTonalButton(
                            onClick = onTogglePreview,
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                        ) {
                            Icon(
                                imageVector = if (isPreviewPlaying) Icons.Default.Stop else Icons.Default.PlayArrow,
                                contentDescription = if (isPreviewPlaying) "Stop preview" else "Play preview",
                                modifier = Modifier.size(18.dp),
                            )
                            Spacer(Modifier.width(4.dp))
                            Text(if (isPreviewPlaying) "Stop" else "Play", maxLines = 1)
                        }
                        FilterChip(
                            selected = clip.useAutoLevel,
                            onClick = onToggleAutoLevel,
                            label = { Text(levelChipText, maxLines = 1) },
                        )
                        IconButton(
                            onClick = onDiscardClip,
                            modifier = Modifier.size(36.dp),
                        ) {
                            Icon(
                                imageVector = Icons.Default.Close,
                                contentDescription = "Discard clip",
                                tint = MaterialTheme.colorScheme.onSecondaryContainer,
                                modifier = Modifier.size(18.dp),
                            )
                        }
                        Spacer(Modifier.weight(1f))
                        OutlinedButton(
                            onClick = onSaveClipOnly,
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                        ) {
                            Icon(Icons.Default.AttachFile, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("Save", maxLines = 1)
                        }
                        Button(
                            onClick = onSendClip,
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(Icons.AutoMirrored.Filled.Send, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("Send", maxLines = 1)
                        }
                    }
                }
            }
        }

        is ClipCaptureState.Sending -> {
            val dur = WavClipCodec.formatDuration(clipState.clip.durationMs)
            Surface(
                shape = RoundedCornerShape(12.dp),
                color = MaterialTheme.colorScheme.surfaceContainerHigh,
                tonalElevation = 2.dp,
                modifier = modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text(
                        text = "${clipState.label} ($dur)…",
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }
            }
        }
    }
}

@Composable
private fun LiveLevelTimeline(
    levels: List<Float>,
    modifier: Modifier = Modifier,
) {
    Box(
        modifier = modifier
            .clip(RoundedCornerShape(8.dp)),
    ) {
        Canvas(modifier = Modifier.fillMaxSize()) {
            drawRect(color = SpecBg)
            // Faint -24 dB & -48 dB reference lines (60 dB scale -> 0.6 and 0.2 from bottom).
            val y24 = size.height * 0.4f
            val y48 = size.height * 0.8f
            drawLine(SpecGrid, Offset(0f, y24), Offset(size.width, y24), strokeWidth = 1f)
            drawLine(SpecGrid, Offset(0f, y48), Offset(size.width, y48), strokeWidth = 1f)

            val slots = 48
            val colW = size.width / slots
            val offset = (slots - levels.size).coerceAtLeast(0)
            for (i in levels.indices) {
                val lv = levels[i].coerceIn(0.03f, 1f)
                val barH = lv * size.height
                val x = (offset + i) * colW
                drawRect(
                    color = spectralColor(lv),
                    topLeft = Offset(x + 1f, size.height - barH),
                    size = Size((colW - 2f).coerceAtLeast(1f), barH),
                )
            }
        }
    }
}

@Composable
private fun SpectralTimeline(
    spectrum: ClipSpectrum,
    durationMs: Long,
    playheadFraction: Float?,
    positionMs: Long?,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Box(
        modifier = modifier
            .clip(RoundedCornerShape(8.dp))
            .clickable(onClick = onClick),
    ) {
        Canvas(modifier = Modifier.fillMaxSize()) {
            drawRect(color = SpecBg)
            val cols = spectrum.columns.coerceAtLeast(1)
            val bands = spectrum.bands.coerceAtLeast(1)
            val cellW = size.width / cols
            val cellH = size.height / bands

            // Draw log-frequency STFT heat map (low frequency at bottom, high at top).
            for (c in 0 until cols) {
                val x = c * cellW
                for (b in 0 until bands) {
                    val v = spectrum.cells[c * bands + b]
                    if (v <= 0.03f) continue
                    val y = size.height - (b + 1) * cellH
                    drawRect(
                        color = spectralColor(v),
                        topLeft = Offset(x, y),
                        size = Size(cellW + 0.6f, cellH + 0.6f),
                    )
                }
            }

            // Subtle peak-envelope trace across the top so quiet passages vs bursts stand out.
            if (spectrum.peaks.size >= 2) {
                val path = Path()
                for (c in spectrum.peaks.indices) {
                    val x = (c + 0.5f) * cellW
                    val y = size.height - spectrum.peaks[c].coerceIn(0f, 1f) * (size.height * 0.88f) - 2f
                    if (c == 0) path.moveTo(x, y) else path.lineTo(x, y)
                }
                drawPath(
                    path = path,
                    color = Color.White.copy(alpha = 0.28f),
                    style = Stroke(width = 1.5f),
                )
            }

            // Crisp live playhead cursor when preview is playing.
            if (playheadFraction != null) {
                val px = (playheadFraction.coerceIn(0f, 1f) * size.width)
                drawRect(
                    color = Color.White.copy(alpha = 0.08f),
                    topLeft = Offset.Zero,
                    size = Size(px, size.height),
                )
                drawLine(
                    color = PlayheadColor,
                    start = Offset(px, 0f),
                    end = Offset(px, size.height),
                    strokeWidth = 3f,
                )
                drawCircle(
                    color = PlayheadColor,
                    radius = 4.5f,
                    center = Offset(px, 5f),
                )
            }
        }

        // Compact time overlay in bottom-right corner.
        val timeText = if (positionMs != null) {
            "${WavClipCodec.formatDuration(positionMs)} / ${WavClipCodec.formatDuration(durationMs)}"
        } else {
            WavClipCodec.formatDuration(durationMs)
        }
        Text(
            text = timeText,
            style = MaterialTheme.typography.labelSmall,
            fontFamily = FontFamily.Monospace,
            color = Color.White.copy(alpha = 0.82f),
            modifier = Modifier
                .align(Alignment.BottomEnd)
                .padding(horizontal = 6.dp, vertical = 2.dp),
        )
    }
}

private fun spectralColor(norm: Float): Color {
    val v = norm.coerceIn(0f, 1f)
    return when {
        v < 0.25f -> lerp(SpecSilent, SpecQuiet, v / 0.25f)
        v < 0.55f -> lerp(SpecQuiet, SpecMid, (v - 0.25f) / 0.30f)
        v < 0.82f -> lerp(SpecMid, SpecWarm, (v - 0.55f) / 0.27f)
        else -> lerp(SpecWarm, SpecHot, (v - 0.82f) / 0.18f)
    }
}
