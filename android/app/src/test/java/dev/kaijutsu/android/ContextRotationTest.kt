package dev.kaijutsu.android

import dev.kaijutsu.android.core.ContextRotation
import dev.kaijutsu.android.core.MobileContextSummary
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ContextRotationTest {

    private fun ctx(
        id: String,
        label: String,
        performer: String? = null,
        archived: Boolean = false,
        isRootConsole: Boolean = false,
    ) = MobileContextSummary(
        contextId = id,
        label = label,
        performer = performer,
        archived = archived,
        isRootConsole = isRootConsole,
    )

    @Test
    fun returnsNullWhenCurrentContextIsStillLive() {
        val contexts = listOf(
            ctx("ctx-astra-1", "astra", performer = "astra", archived = false),
            ctx("ctx-console", "console", isRootConsole = true),
        )
        assertNull(
            ContextRotation.findRotatedSuccessor(
                contexts = contexts,
                currentContextId = "ctx-astra-1",
                previousLiveLabel = "astra",
            ),
        )
    }

    @Test
    fun detectsRotationWhenPredecessorArchivesAndLabelMovesToSuccessor() {
        val contexts = listOf(
            ctx("01a200010000", "01a20001", performer = "astra", archived = true),
            ctx("01a200020000", "astra", performer = "astra", archived = false),
            ctx("01a200030000", "console", isRootConsole = true),
        )
        val rotated = ContextRotation.findRotatedSuccessor(
            contexts = contexts,
            currentContextId = "01a200010000",
            previousLiveLabel = "astra",
        )
        assertEquals("01a200010000", rotated?.oldContextId)
        assertEquals("astra", rotated?.oldLabel)
        assertEquals("01a200020000", rotated?.successorId)
        assertEquals("astra", rotated?.successorLabel)
    }

    @Test
    fun fallsBackToUniquePerformerWhenUnlabeled() {
        val contexts = listOf(
            ctx("01a200010000", "01a20001", performer = "astra", archived = true),
            ctx("01a200020000", "astra-next", performer = "astra", archived = false),
        )
        val rotated = ContextRotation.findRotatedSuccessor(
            contexts = contexts,
            currentContextId = "01a200010000",
            previousLiveLabel = null,
        )
        assertEquals("01a200020000", rotated?.successorId)
        assertEquals("astra-next", rotated?.successorLabel)
    }

    @Test
    fun doesNotGuessWhenMultipleLiveSiblingLanesSharePerformerAndLabelDoesNotMatch() {
        val contexts = listOf(
            ctx("01a200010000", "01a20001", performer = "coder", archived = true),
            ctx("01a200020000", "lane-a", performer = "coder", archived = false),
            ctx("01a200030000", "lane-b", performer = "coder", archived = false),
        )
        assertNull(
            ContextRotation.findRotatedSuccessor(
                contexts = contexts,
                currentContextId = "01a200010000",
                previousLiveLabel = "lane-old",
            ),
        )
    }

    @Test
    fun resolveInitialContextFollowsRotatedSavedContextInsteadOfFallingBackToConsole() {
        val contexts = listOf(
            ctx("01a200010000", "01a20001", performer = "astra", archived = true),
            ctx("01a200020000", "astra", performer = "astra", archived = false),
            ctx("01a200030000", "console", isRootConsole = true),
        )
        val picked = ContextRotation.resolveInitialContext(
            contexts = contexts,
            savedContextId = "01a200010000",
            savedContextLabel = "astra",
        )
        assertEquals("01a200020000", picked?.contextId)
    }

    @Test
    fun resolveInitialContextFallsBackToRootConsoleWhenArchivedWithoutSuccessor() {
        val contexts = listOf(
            ctx("01a200010000", "scratch", performer = null, archived = true),
            ctx("01a200030000", "console", isRootConsole = true),
        )
        val picked = ContextRotation.resolveInitialContext(
            contexts = contexts,
            savedContextId = "01a200010000",
            savedContextLabel = "scratch",
        )
        assertEquals("01a200030000", picked?.contextId)
    }
}
