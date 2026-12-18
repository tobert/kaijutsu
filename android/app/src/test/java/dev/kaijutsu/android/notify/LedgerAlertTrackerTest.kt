package dev.kaijutsu.android.notify

import dev.kaijutsu.android.core.MobileAskOffer
import dev.kaijutsu.android.core.MobileAskRow
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LedgerAlertTrackerTest {
    private fun ask(
        id: String,
        createdAtMs: Long,
        forMe: Boolean,
        open: Boolean = true,
    ): MobileAskRow = MobileAskRow(
        requestId = id,
        status = if (open) "pending" else "allowed",
        isOpen = open,
        origin = "tool",
        contextId = "ctx-1",
        contextLabel = "astra",
        performer = "kohai",
        createdAtMs = createdAtMs,
        offer = MobileAskOffer(review = forMe),
    )

    @Test
    fun alertsImmediatelyForMeAndAfterTwoMinutesForAnyOpenAsk() {
        val tracker = LedgerAlertTracker(staleAfterMs = 120_000L)
        val mine = ask("ask-1", createdAtMs = 10_000L, forMe = true)
        val other = ask("ask-2", createdAtMs = 10_000L, forMe = false)

        // At t = 15s (5s old): only ask-1 (for me) fires.
        val d1 = tracker.evaluate(listOf(mine, other), nowMs = 15_000L)
        assertEquals(1, d1.toNotify.size)
        assertEquals("ask-1", d1.toNotify[0].requestId)
        assertEquals(LedgerAlertKind.ForMe, d1.toNotify[0].kind)
        assertTrue(d1.toCancelRequestIds.isEmpty())

        // At t = 90s (80s old): no duplicates.
        val d2 = tracker.evaluate(listOf(mine, other), nowMs = 90_000L)
        assertTrue(d2.toNotify.isEmpty())

        // At t = 135s (125s old > 2m): BOTH fire once as Stale.
        val d3 = tracker.evaluate(listOf(mine, other), nowMs = 135_000L)
        assertEquals(2, d3.toNotify.size)
        assertTrue(d3.toNotify.all { it.kind == LedgerAlertKind.Stale })

        // At t = 200s: still silent (no spam).
        val d4 = tracker.evaluate(listOf(mine, other), nowMs = 200_000L)
        assertTrue(d4.toNotify.isEmpty())

        // When ask-1 closes, it is returned in toCancelRequestIds so the shade clears automatically.
        val d5 = tracker.evaluate(listOf(other), nowMs = 205_000L)
        assertTrue(d5.toNotify.isEmpty())
        assertEquals(setOf("ask-1"), d5.toCancelRequestIds)
    }
}
