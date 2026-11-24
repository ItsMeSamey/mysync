package com.smallthingz.centeralssh

import org.json.JSONObject
import org.json.JSONTokener
import org.junit.Assert.*
import org.junit.Test

class TerminalOutputReaderTest {
    private class Timer(val fire: () -> Unit) { var cancelled = false }
    private class Fixture {
        val replies = mutableListOf<(String?) -> Unit>()
        val timers = mutableListOf<Timer>()
        var accepted = true
        val reader = TerminalOutputReader(
            evaluate = { reply -> replies.add(reply); accepted },
            scheduleTimeout = { fire ->
                val timer = Timer(fire).also(timers::add)
                val cancel: () -> Unit = { timer.cancelled = true }
                cancel
            },
        ).also { it.setActive(true) }
    }
    private fun payload(text: String, truncated: Boolean = false): String = JSONObject.quote(
        JSONObject().put("text", text).put("truncated", truncated)
            .put("bufferType", "normal").put("rowsRead", 1).put("rowsAvailable", 1)
            .put("startsWrapped", false).put("columnsTruncated", false).toString(),
    )

    @Test
    fun manualRefreshKeepsThePreviousSnapshotUntilItsOwnReply() {
        val f = Fixture()
        f.reader.open()
        assertTrue(f.reader.waiting)
        f.replies.single()(payload("first"))
        assertEquals("first", f.reader.snapshot?.text)
        assertTrue(f.timers.single().cancelled)
        assertFalse(f.reader.occupied)
        f.reader.refresh()
        assertEquals("first", f.reader.snapshot?.text)
        f.replies.last()(payload("second", true))
        assertEquals(TerminalOutputSnapshot("second", true), f.reader.snapshot)
        assertEquals(2, f.replies.size)
    }

    @Test
    fun uiTimeoutDoesNotReleaseTheActualRendererSlotOrAcceptItsLateText() {
        val f = Fixture()
        f.reader.open()
        f.timers.single().fire()
        assertFalse(f.reader.waiting)
        assertTrue(f.reader.occupied)
        f.reader.refresh()
        assertEquals(1, f.replies.size)
        f.replies.single()(payload("expired secret"))
        assertNull(f.reader.snapshot)
        assertFalse(f.reader.occupied)
        assertTrue(f.reader.error.orEmpty().contains("expired"))
        f.reader.refresh()
        f.replies.last()(payload("current"))
        assertEquals("current", f.reader.snapshot?.text)
    }

    @Test
    fun dismissAndReopenCannotQueueAnotherRequestOrReuseTheOldGeneration() {
        val f = Fixture()
        f.reader.open()
        f.reader.dismiss()
        assertTrue(f.timers.single().cancelled)
        assertTrue(f.reader.occupied)
        f.reader.open()
        assertEquals(1, f.replies.size)
        f.replies.single()(payload("previous opening"))
        assertNull(f.reader.snapshot)
        assertFalse(f.reader.occupied)
        assertEquals("Refresh to read output.", f.reader.error)
        f.reader.refresh()
        f.replies.last()(payload("new opening"))
        assertEquals("new opening", f.reader.snapshot?.text)
    }

    @Test
    fun hiddenPaneDiscardsSnapshotAndRejectsOldCallbacksWithoutAffectingNewPane() {
        val old = Fixture()
        val current = Fixture()
        old.reader.open()
        old.reader.setActive(false)
        old.reader.open()
        assertFalse(old.reader.showing)
        current.reader.open()
        old.replies.single()(payload("hidden"))
        assertNull(old.reader.snapshot)
        assertTrue(current.reader.occupied)
        current.replies.single()(payload("visible"))
        assertEquals("visible", current.reader.snapshot?.text)
        old.reader.setActive(true)
        old.reader.open()
        assertEquals(2, old.replies.size)
    }

    @Test
    fun rendererLossClearsSnapshotAndPendingRequestAndRemainsExplicitlyUnavailable() {
        val f = Fixture()
        f.reader.open()
        f.replies.single()(payload("before crash"))
        f.reader.refresh()
        f.reader.rendererGone()
        f.reader.rendererGone()
        assertNull(f.reader.snapshot)
        assertFalse(f.reader.occupied)
        assertTrue(f.timers.all { it.cancelled })
        f.replies.last()(payload("dead display"))
        assertNull(f.reader.snapshot)
        assertTrue(f.reader.error.orEmpty().contains("display stopped"))
        f.reader.dismiss()
        f.reader.open()
        f.reader.refresh()
        assertEquals(2, f.replies.size)
        assertTrue(f.reader.error.orEmpty().contains("display stopped"))
    }

    @Test
    fun rendererFailureBeforeFirstAttachmentCanStillExplainUnavailableOutput() {
        val f = Fixture()
        f.reader.setActive(false)
        f.reader.rendererGone()
        f.reader.setActive(true)
        f.reader.open()
        assertTrue(f.reader.showing)
        assertTrue(f.reader.error.orEmpty().contains("display stopped"))
        assertTrue(f.replies.isEmpty())
    }

    @Test
    fun finalCloseClearsTextCancelsTimerAndIgnoresLateCallbacks() {
        val f = Fixture()
        f.reader.open()
        f.replies.single()(payload("private output"))
        f.reader.refresh()
        f.reader.close()
        f.reader.close()
        f.replies.last()(payload("late output"))
        f.reader.open()
        assertFalse(f.reader.showing)
        assertFalse(f.reader.occupied)
        assertNull(f.reader.snapshot)
        assertTrue(f.timers.all { it.cancelled })
        assertEquals(2, f.replies.size)
    }

    @Test
    fun rejectedEvaluationReleasesItsSlotWithoutLeakingReturnedText() {
        val f = Fixture()
        f.accepted = false
        f.reader.open()
        assertFalse(f.reader.waiting)
        assertFalse(f.reader.occupied)
        assertTrue(f.timers.single().cancelled)
        f.replies.single()(payload("rejected"))
        assertNull(f.reader.snapshot)
        assertEquals("Output could not be read. Refresh to try again.", f.reader.error)
    }

    @Test
    fun synchronousCallbackCompletesAndCancelsTheAlreadyRegisteredTimeout() {
        val timer = Timer { }
        val reader = TerminalOutputReader(
            evaluate = { reply -> reply(payload("synchronous")); true },
            scheduleTimeout = { { timer.cancelled = true } },
        )
        reader.setActive(true)
        reader.open()
        assertEquals("synchronous", reader.snapshot?.text)
        assertTrue(timer.cancelled)
        assertFalse(reader.occupied)
    }

    @Test
    fun failedTimeoutRegistrationNeverEvaluatesOrLeavesAnOccupiedSlot() {
        var evaluations = 0
        val reader = TerminalOutputReader(
            evaluate = { evaluations++; true },
            scheduleTimeout = { error("Cannot schedule") },
        )
        reader.setActive(true)
        reader.open()
        assertEquals(0, evaluations)
        assertFalse(reader.occupied)
        assertFalse(reader.waiting)
        assertNull(reader.snapshot)
    }

    @Test
    fun malformedAndOversizedRepliesKeepTheLastSnapshotAndShowOnlyGenericErrors() {
        val f = Fixture()
        f.reader.open()
        f.replies.last()(payload("safe previous snapshot"))
        for (bad in listOf(null, "private invalid JSON", payload("x".repeat(16_385)),
            "x".repeat(TerminalOutputSnapshot.MAX_CALLBACK_UNITS + 1))) {
            f.reader.refresh()
            f.replies.last()(bad)
            assertEquals("safe previous snapshot", f.reader.snapshot?.text)
            assertEquals("Output could not be read. Refresh to try again.", f.reader.error)
            assertFalse(f.reader.occupied)
        }
    }

    @Test
    fun decoderAcceptsBoundedEscapedUnicodeAndRejectsAnUnmarkedPartialSnapshot() {
        val text = "\u0000\"\\\n" + "\uD83D\uDE00" + "e\u0301"
        assertEquals(text, TerminalOutputSnapshot.decode(payload(text)).text)
        val inner = JSONObject(JSONTokener(payload("x")).nextValue() as String)
        inner.put("startsWrapped", true)
        try {
            TerminalOutputSnapshot.decode(JSONObject.quote(inner.toString()))
            fail("Partial output must be disclosed")
        } catch (_: IllegalArgumentException) { }
    }
}
