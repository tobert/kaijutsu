package dev.kaijutsu.android

import dev.kaijutsu.android.core.AbcSystemMeta
import dev.kaijutsu.android.core.MobileBeatSnapshot
import dev.kaijutsu.android.core.MobileBlock
import dev.kaijutsu.android.core.MobileVisual
import dev.kaijutsu.android.core.PedalAction
import dev.kaijutsu.android.core.StandState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class StandStateTest {
    private fun abcBlock(id: String, title: String): MobileBlock = MobileBlock(
        id = id,
        role = "model",
        kind = "text",
        status = "done",
        tone = "assistant",
        collapsed = false,
        canFold = false,
        text = "```abc\nX:1\nT:$title\nK:C\nCDEF|\n```",
        visuals = listOf(
            MobileVisual(
                kind = "abc_score",
                source = "X:1\nT:$title\nK:C\nCDEF|",
                title = title,
                summary = "♪ $title · K:C · M:4/4",
            ),
        ),
    )

    @Test
    fun followTracksLatestWhilePinNeverYanksAndSurfacesPendingBanner() {
        val b1 = abcBlock("b1", "Verse")
        val b2 = abcBlock("b2", "Chorus")
        val charts = StandState.extractCharts(listOf(b1, b2))
        assertEquals(2, charts.size)

        // Following mode selects latest chart with no pending banner.
        val following = StandState.resolveChartSelection(charts, pinnedKey = null, dismissedPendingKey = null)
        assertEquals("b2:0", following.active?.key)
        assertNull(following.pendingNewer)

        // Pinned on Verse keeps Verse active and surfaces Chorus as pendingNewer.
        val pinned = StandState.resolveChartSelection(charts, pinnedKey = "b1:0", dismissedPendingKey = null)
        assertEquals("b1:0", pinned.active?.key)
        assertEquals("b2:0", pinned.pendingNewer?.key)

        // Dismissing Chorus banner keeps Verse pinned cleanly.
        val dismissed = StandState.resolveChartSelection(charts, pinnedKey = "b1:0", dismissedPendingKey = "b2:0")
        assertEquals("b1:0", dismissed.active?.key)
        assertNull(dismissed.pendingNewer)
    }

    @Test
    fun paginatesWholeSystemsWithoutClipping() {
        val systems = listOf(
            AbcSystemMeta(0, 1000, 220),
            AbcSystemMeta(1, 1000, 220),
            AbcSystemMeta(2, 1000, 220),
            AbcSystemMeta(3, 1000, 220),
            AbcSystemMeta(4, 1000, 220),
        )
        // 500 px tall canvas fits 2 systems (220 + 24 + 220 = 464 <= 500), 3rd wraps to page 2.
        val pages = StandState.paginateSystems(systems, availableHeightPx = 500, systemGapPx = 24)
        assertEquals(listOf(0..1, 2..3, 4..4), pages)
    }

    @Test
    fun visualBeatCompensatesForBluetoothLatencyWhenMonitorEnabled() {
        // 120 BPM == 2.0 beats/sec (500 ms per beat).
        val snap = MobileBeatSnapshot(active = true, beat = 8.0, tempoBps = 2.0, bpm = 120.0)
        // 500 ms after anchor, raw beat would be 9.0.
        // With 200 ms Bluetooth audio latency and 16.67 ms (60 Hz) display latency (~183.3 ms net),
        // visual beat lags raw beat by ~0.367 beats -> ~8.633 so visual hits dead-on with BT audio.
        val btBeat = StandState.computeVisualBeat(
            snap = snap,
            anchoredAtMonoMs = 1000L,
            nowMonoMs = 1500L,
            audioLatencyMs = 200L,
            displayHz = 60,
            manualNudgeMs = 0L,
            monitorEnabled = true,
        )
        assertEquals(8.633, btBeat, 0.01)

        // When Audio Monitor is OFF (listening to room speakers), BT latency is NOT applied.
        val roomBeat = StandState.computeVisualBeat(
            snap = snap,
            anchoredAtMonoMs = 1000L,
            nowMonoMs = 1500L,
            audioLatencyMs = 200L,
            displayHz = 60,
            manualNudgeMs = 0L,
            monitorEnabled = false,
        )
        assertEquals(9.033, roomBeat, 0.01)
    }

    @Test
    fun mapsBluetoothPedalKeycodesToPageTurns() {
        assertEquals(PedalAction.NextPage, StandState.mapHardwareKeyToPedal(93)) // KEYCODE_PAGE_DOWN
        assertEquals(PedalAction.NextPage, StandState.mapHardwareKeyToPedal(22)) // KEYCODE_DPAD_RIGHT
        assertEquals(PedalAction.PrevPage, StandState.mapHardwareKeyToPedal(92)) // KEYCODE_PAGE_UP
        assertEquals(PedalAction.PrevPage, StandState.mapHardwareKeyToPedal(21)) // KEYCODE_DPAD_LEFT
        assertNull(StandState.mapHardwareKeyToPedal(29)) // KEYCODE_A
    }
}
