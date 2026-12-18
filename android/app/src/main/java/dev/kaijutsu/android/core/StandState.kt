package dev.kaijutsu.android.core

import kotlin.math.max

/**
 * One chart or visual item surfaced in Stand Mode from a transcript block.
 */
data class StandChartItem(
    val key: String,
    val blockId: String,
    val visual: MobileVisual,
    val shortTabLabel: String,
)

/**
 * Pure state resolution for Follow vs Pin chart selection in Music Stand Mode.
 * Never yanks the visible chart while pinned — instead surfaces [pendingNewer]
 * so the player can switch between phrases with one tap.
 */
data class StandChartSelection(
    val charts: List<StandChartItem>,
    val active: StandChartItem?,
    val pendingNewer: StandChartItem?,
)

enum class PedalAction { NextPage, PrevPage }

object StandState {
    /**
     * Extract all ABC score charts in chronological order from transcript blocks.
     */
    fun extractCharts(blocks: List<MobileBlock>): List<StandChartItem> {
        val out = mutableListOf<StandChartItem>()
        var ordinal = 1
        for (block in blocks) {
            for ((idx, visual) in block.visuals.withIndex()) {
                if (visual.kind != "abc_score") continue
                val title = visual.title?.takeIf { it.isNotBlank() } ?: "Score $ordinal"
                out.add(
                    StandChartItem(
                        key = "${block.id}:$idx",
                        blockId = block.id,
                        visual = visual,
                        shortTabLabel = "$ordinal. $title",
                    ),
                )
                ordinal += 1
            }
        }
        return out
    }

    /**
     * Resolve which chart should be displayed and whether a newer chart is
     * waiting behind a non-yanking banner.
     */
    fun resolveChartSelection(
        charts: List<StandChartItem>,
        pinnedKey: String?,
        dismissedPendingKey: String?,
    ): StandChartSelection {
        if (charts.isEmpty()) {
            return StandChartSelection(emptyList(), null, null)
        }
        val latest = charts.last()
        if (pinnedKey == null) {
            return StandChartSelection(charts = charts, active = latest, pendingNewer = null)
        }
        val pinned = charts.firstOrNull { it.key == pinnedKey }
        if (pinned == null) {
            return StandChartSelection(charts = charts, active = latest, pendingNewer = null)
        }
        val pending = if (latest.key != pinned.key && latest.key != dismissedPendingKey) {
            latest
        } else {
            null
        }
        return StandChartSelection(charts = charts, active = pinned, pendingNewer = pending)
    }

    /**
     * Group measured engraved systems into whole-system pages that fit cleanly
     * inside [availableHeightPx] without ever slicing a staff mid-system.
     */
    fun paginateSystems(
        systems: List<AbcSystemMeta>,
        availableHeightPx: Int,
        systemGapPx: Int = 24,
    ): List<IntRange> {
        if (systems.isEmpty()) return emptyList()
        val budget = max(availableHeightPx, 1)
        val pages = mutableListOf<IntRange>()
        var start = 0
        while (start < systems.size) {
            var used = systems[start].height
            var end = start
            while (end + 1 < systems.size) {
                val nextCost = systemGapPx + systems[end + 1].height
                if (used + nextCost <= budget) {
                    used += nextCost
                    end += 1
                } else {
                    break
                }
            }
            pages.add(start..end)
            start = end + 1
        }
        return pages
    }

    /**
     * Compute the A/V-compensated fractional visual beat at [nowMonoMs].
     *
     * When [monitorEnabled] is true, subtracts `(audioLatencyMs - displayLatMs + manualNudgeMs)`
     * so the visual pulse lands simultaneously with acoustic output (including
     * 150–250 ms Bluetooth A2DP pipelines). When [monitorEnabled] is false
     * (listening to studio speakers / eurorack in the room), only applies
     * `(manualNudgeMs - displayLatMs)`.
     */
    fun computeVisualBeat(
        snap: MobileBeatSnapshot,
        anchoredAtMonoMs: Long,
        nowMonoMs: Long,
        audioLatencyMs: Long,
        displayHz: Int,
        manualNudgeMs: Long,
        monitorEnabled: Boolean,
    ): Double {
        if (!snap.active || snap.tempoBps <= 0.0) return 0.0
        val displayLatMs = 1000.0 / displayHz.coerceIn(30, 240).toDouble()
        val visualOffsetMs = if (monitorEnabled) {
            audioLatencyMs.toDouble() - displayLatMs + manualNudgeMs.toDouble()
        } else {
            manualNudgeMs.toDouble() - displayLatMs
        }
        val elapsedSec = ((nowMonoMs - anchoredAtMonoMs).toDouble() - visualOffsetMs) / 1000.0
        return (snap.beat + elapsedSec * snap.tempoBps).coerceAtLeast(0.0)
    }

    /**
     * Map standard Android `KeyEvent.KEYCODE_*` values emitted by Bluetooth
     * page-turner pedals (AirTurn, PageFlip, Donner, Lekato, etc.) to page actions.
     *
     * Constants match `android.view.KeyEvent` directly so this stays pure JVM-testable:
     * - `93` = `KEYCODE_PAGE_DOWN`, `22` = `KEYCODE_DPAD_RIGHT`, `20` = `KEYCODE_DPAD_DOWN`, `87` = `KEYCODE_MEDIA_NEXT`
     * - `92` = `KEYCODE_PAGE_UP`, `21` = `KEYCODE_DPAD_LEFT`, `19` = `KEYCODE_DPAD_UP`, `88` = `KEYCODE_MEDIA_PREVIOUS`
     */
    fun mapHardwareKeyToPedal(keyCode: Int): PedalAction? = when (keyCode) {
        93, 22, 20, 87 -> PedalAction.NextPage
        92, 21, 19, 88 -> PedalAction.PrevPage
        else -> null
    }
}
