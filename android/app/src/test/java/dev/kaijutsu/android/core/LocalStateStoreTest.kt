package dev.kaijutsu.android.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class LocalStateStoreTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    private fun block(id: String, text: String = "msg"): MobileBlock = MobileBlock(
        id = id,
        role = "model",
        kind = "text",
        status = "done",
        tone = "assistant",
        collapsed = false,
        canFold = false,
        text = text,
    )

    @Test
    fun resolvesChatScrollTargetByBlockIdOrBottomFallback() {
        val blocks = listOf(block("b1"), block("b2"), block("b3"), block("b4"))

        // Empty list returns null.
        assertNull(ReadingPositionMath.resolveChatScrollTarget(emptyList(), null))

        // Default / atBottom snaps straight to last index.
        assertEquals(3 to 0, ReadingPositionMath.resolveChatScrollTarget(blocks, null))
        assertEquals(
            3 to 0,
            ReadingPositionMath.resolveChatScrollTarget(
                blocks,
                ChatScrollAnchor(blockId = "b1", offsetPx = 80, atBottom = true),
            ),
        )

        // Mid-conversation anchor snaps directly to the matching block ID + offset.
        assertEquals(
            1 to 42,
            ReadingPositionMath.resolveChatScrollTarget(
                blocks,
                ChatScrollAnchor(blockId = "b2", offsetPx = 42, atBottom = false),
            ),
        )

        // Missing block ID falls back cleanly to tail.
        assertEquals(
            3 to 0,
            ReadingPositionMath.resolveChatScrollTarget(
                blocks,
                ChatScrollAnchor(blockId = "gone", offsetPx = 10, atBottom = false),
            ),
        )

        assertTrue(ReadingPositionMath.isNearBottom(lastVisibleIndex = 3, totalCount = 4))
        assertTrue(ReadingPositionMath.isNearBottom(lastVisibleIndex = 2, totalCount = 4))
        assertFalse(ReadingPositionMath.isNearBottom(lastVisibleIndex = 1, totalCount = 4))
    }

    @Test
    fun standPagePreservesPositionAcrossRestoresAndBlipsButResetsOnChartChange() {
        // Initial mount (previousChartKey == null) preserves saved page 2!
        assertEquals(
            2,
            ReadingPositionMath.resolveStandPageOnChartChange(
                previousChartKey = null,
                nextChartKey = "chartA:0",
                currentPage = 2,
                totalPages = 4,
            ),
        )

        // Same chart refreshed after reconnect blip preserves page 2!
        assertEquals(
            2,
            ReadingPositionMath.resolveStandPageOnChartChange(
                previousChartKey = "chartA:0",
                nextChartKey = "chartA:0",
                currentPage = 2,
                totalPages = 4,
            ),
        )

        // Switching to a genuinely different chart resets cleanly to page 0.
        assertEquals(
            0,
            ReadingPositionMath.resolveStandPageOnChartChange(
                previousChartKey = "chartA:0",
                nextChartKey = "chartB:0",
                currentPage = 2,
                totalPages = 4,
            ),
        )

        // Zooming in/out clamps page safely within totalPages.
        assertEquals(
            1,
            ReadingPositionMath.resolveStandPageOnChartChange(
                previousChartKey = "chartA:0",
                nextChartKey = "chartA:0",
                currentPage = 3,
                totalPages = 2,
            ),
        )
    }

    @Test
    fun localStateStorePersistsTranscriptsAndContextsToAppPrivateCache() {
        val dir = tempFolder.newFolder("state")
        val store1 = LocalStateStore(dir)
        val ctx = MobileContextSummary(contextId = "ctx-astra-1", label = "astra")
        val blocks = listOf(block("b1", "first"), block("b2", "second"))

        store1.saveContexts(listOf(ctx))
        store1.saveTranscript("ctx-astra-1", blocks)

        // Fresh LocalStateStore instance simulates cold launch in airplane mode.
        val store2 = LocalStateStore(dir)
        assertEquals(listOf(ctx), store2.loadContexts())
        assertEquals(blocks, store2.loadTranscript("ctx-astra-1"))
    }
}
