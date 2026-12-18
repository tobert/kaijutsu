package dev.kaijutsu.android.ui

import androidx.compose.foundation.Canvas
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
import androidx.compose.material.icons.filled.Piano
import androidx.compose.material3.Button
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
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.midi.CapturedMidiClip
import dev.kaijutsu.android.midi.MidiCodec
import dev.kaijutsu.android.midi.MidiMonitorState
import dev.kaijutsu.android.speech.WavClipCodec

private val RollBg = Color(0xFF12151C)
private val RollGrid = Color(0x1FFFFFFF)
private val NoteSoft = Color(0xFF2FA4B8)
private val NoteLoud = Color(0xFFF3B842)
private val SustainRibbon = Color(0xFFE0A42B)

/**
 * Compact MIDI rolling-buffer preview strip shared by [StandScreen] and
 * [ChatScreen]. Displays an inline piano-roll + CC 64 sustain ribbon, quick
 * `15s / 30s / 60s` re-slice pills, explicit destination/provider label, and
 * distinct **Discard** / **Save** (CAS + Asset only) / **Send** (triggers turn).
 */
@Composable
fun MidiClipStrip(
    midiState: MidiMonitorState,
    destinationLabel: String,
    hasCaption: Boolean,
    onResliceWindow: (Int) -> Unit,
    onDiscard: () -> Unit,
    onSaveOnly: () -> Unit,
    onSend: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val clip = midiState.stagedClip ?: return
    val uploading = midiState.uploadingLabel

    if (!uploading.isNullOrBlank()) {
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
                    text = "$uploading (${WavClipCodec.formatDuration(clip.durationMs)})…",
                    style = MaterialTheme.typography.labelLarge,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
            }
        }
        return
    }

    val dur = WavClipCodec.formatDuration(clip.durationMs)
    val susLabel = if (clip.usedSustain) " · Sustain" else ""

    Surface(
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.tertiaryContainer,
        tonalElevation = 2.dp,
        modifier = modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 10.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    imageVector = Icons.Default.Piano,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onTertiaryContainer,
                    modifier = Modifier.size(16.dp),
                )
                val gapLabel = if (clip.hasGaps) " · ${clip.gaps.size} gap" else ""
                Text(
                    text = "MIDI · $dur · ${clip.noteCount}n$susLabel$gapLabel",
                    style = MaterialTheme.typography.labelLarge,
                    fontWeight = FontWeight.SemiBold,
                    color = MaterialTheme.colorScheme.onTertiaryContainer,
                    maxLines = 1,
                )
                Spacer(Modifier.weight(1f))
                if (destinationLabel.isNotBlank()) {
                    Text(
                        text = "→ $destinationLabel",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onTertiaryContainer.copy(alpha = 0.85f),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            MidiPianoRollCanvas(
                clip = clip,
                modifier = Modifier
                    .fillMaxWidth()
                    .height(54.dp),
            )

            if (hasCaption) {
                Text(
                    text = "Will send with your draft note + MIDI note summary",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onTertiaryContainer.copy(alpha = 0.8f),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                for (sec in listOf(15, 30, 60)) {
                    FilterChip(
                        selected = clip.windowSec == sec,
                        onClick = { onResliceWindow(sec) },
                        label = { Text("${sec}s", maxLines = 1) },
                    )
                }
                IconButton(
                    onClick = onDiscard,
                    modifier = Modifier.size(36.dp),
                ) {
                    Icon(
                        imageVector = Icons.Default.Close,
                        contentDescription = "Discard MIDI clip",
                        tint = MaterialTheme.colorScheme.onTertiaryContainer,
                        modifier = Modifier.size(18.dp),
                    )
                }
                Spacer(Modifier.weight(1f))
                OutlinedButton(
                    onClick = onSaveOnly,
                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                ) {
                    Icon(Icons.Default.AttachFile, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("Save", maxLines = 1)
                }
                Button(
                    onClick = onSend,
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

@Composable
private fun MidiPianoRollCanvas(
    clip: CapturedMidiClip,
    modifier: Modifier = Modifier,
) {
    val minP = clip.notes.minOfOrNull { it.pitch } ?: 48
    val maxP = clip.notes.maxOfOrNull { it.pitch } ?: 72
    val lowP = (minP - 2).coerceAtLeast(21)
    val highP = (maxP + 2).coerceAtMost(108).coerceAtLeast(lowP + 12)
    val spanP = (highP - lowP).toFloat().coerceAtLeast(12f)
    val durF = clip.durationMs.toFloat().coerceAtLeast(250f)

    Box(modifier = modifier.clip(RoundedCornerShape(8.dp))) {
        Canvas(modifier = Modifier.fillMaxSize()) {
            drawRect(color = RollBg)
            val sustainBandH = 8f
            val rollH = (size.height - sustainBandH - 4f).coerceAtLeast(20f)

            // Subtle octave C reference lines.
            for (p in lowP..highP) {
                if (p % 12 == 0) {
                    val y = rollH * (1f - (p - lowP) / spanP)
                    drawLine(RollGrid, Offset(0f, y), Offset(size.width, y), strokeWidth = 1f)
                }
            }

            // Velocity-tinted note bars.
            val noteH = (rollH / spanP).coerceIn(3f, 8f)
            for (note in clip.notes) {
                val x0 = (note.startMs / durF) * size.width
                val x1 = (note.endMs / durF) * size.width
                val w = (x1 - x0).coerceAtLeast(3f)
                val y = rollH * (1f - (note.pitch - lowP) / spanP) - noteH / 2f
                val velNorm = (note.velocity / 127f).coerceIn(0f, 1f)
                drawRoundRect(
                    color = lerp(NoteSoft, NoteLoud, velNorm),
                    topLeft = Offset(x0, y.coerceIn(1f, rollH - noteH)),
                    size = Size(w, noteH),
                    cornerRadius = CornerRadius(2f, 2f),
                )
            }

            // Explicit discontinuity gap markers (e.g. USB unplug/reconnect).
            for (gap in clip.gaps) {
                val gx = ((gap.timeMs / durF) * size.width).coerceIn(1f, size.width - 1f)
                drawLine(
                    color = SustainRibbon,
                    start = Offset(gx, 0f),
                    end = Offset(gx, size.height),
                    strokeWidth = 2f,
                )
            }

            // Bottom CC 64 sustain pedal ribbon.
            val ribbonTop = size.height - sustainBandH
            drawLine(RollGrid, Offset(0f, ribbonTop), Offset(size.width, ribbonTop), strokeWidth = 1f)
            for (sus in clip.sustainSpans) {
                val x0 = (sus.startMs / durF) * size.width
                val x1 = (sus.endMs / durF) * size.width
                drawRect(
                    color = SustainRibbon.copy(alpha = 0.8f),
                    topLeft = Offset(x0, ribbonTop + 1.5f),
                    size = Size((x1 - x0).coerceAtLeast(2f), sustainBandH - 3f),
                )
            }
        }

        Text(
            text = "${MidiCodec.pitchName(minP)}–${MidiCodec.pitchName(maxP)}",
            style = MaterialTheme.typography.labelSmall,
            fontFamily = FontFamily.Monospace,
            color = Color.White.copy(alpha = 0.75f),
            modifier = Modifier
                .align(Alignment.TopEnd)
                .padding(horizontal = 6.dp, vertical = 2.dp),
        )
    }
}
