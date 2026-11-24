package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test

/** Geometry admission/replay only; actual WebView layout and framed transport run separately. */
class TerminalGeometryStateTest {
    private val hello = TerminalSize(80, 24)

    private class Fixture {
        var admit = true
        val attempts = mutableListOf<TerminalSize>()
        val accepted = mutableListOf<TerminalSize>()
        val state = TerminalGeometryState { size ->
            attempts += size
            if (admit) accepted += size
            admit
        }
    }

    @Test fun returningToActiveReplaysOnlyTheLatestInactiveGrid() {
        val f = Fixture()
        val first = TerminalSize(100, 30)
        val superseded = TerminalSize(120, 36)
        val latest = TerminalSize(144, 42)
        f.state.started(hello)
        f.state.setActive(true)
        f.state.update(first)
        assertEquals(listOf(first), f.accepted)

        f.state.setActive(false)
        f.state.update(superseded)
        f.state.update(latest)
        f.state.update(latest.copy())
        assertEquals(listOf(first), f.attempts)

        f.state.setActive(true)
        assertEquals(listOf(first, latest), f.attempts)
        assertEquals(listOf(first, latest), f.accepted)
        f.state.setActive(true)
        f.state.setActive(false)
        f.state.setActive(true)
        assertEquals(listOf(first, latest), f.attempts)
    }

    @Test fun geometryBeforeStartWaitsAndKeepsOnlyItsLatestValue() {
        val f = Fixture()
        val earlier = TerminalSize(96, 28)
        val latest = TerminalSize(132, 40)
        f.state.setActive(true)
        f.state.update(earlier)
        f.state.update(latest)
        f.state.setActive(true)
        assertTrue(f.attempts.isEmpty())

        f.state.started(hello)

        assertEquals(listOf(latest), f.attempts)
        assertEquals(listOf(latest), f.accepted)
        f.state.update(latest.copy())
        assertEquals(listOf(latest), f.attempts)
    }

    @Test fun initialHelloAndRepeatedAcceptedSizesDoNotSendDuplicateResizeFrames() {
        val f = Fixture()
        f.state.update(hello.copy())
        f.state.started(hello)
        f.state.setActive(true)
        f.state.update(hello.copy())
        assertTrue(f.attempts.isEmpty())

        val changed = TerminalSize(101, 31)
        f.state.update(changed)
        f.state.update(changed.copy())
        f.state.started(TerminalSize(50, 20))
        f.state.setActive(false)
        f.state.setActive(true)

        assertEquals(listOf(changed), f.attempts)
        assertEquals(listOf(changed), f.accepted)
    }

    @Test fun rejectedResizeIsNotCachedAndTheSameGridCanRetryOnUpdate() {
        val f = Fixture()
        val changed = TerminalSize(110, 34)
        f.state.started(hello)
        f.state.setActive(true)
        f.admit = false

        f.state.update(changed)
        assertEquals(listOf(changed), f.attempts)
        assertTrue(f.accepted.isEmpty())

        f.admit = true
        f.state.update(changed.copy())
        assertEquals(listOf(changed, changed), f.attempts)
        assertEquals(listOf(changed), f.accepted)
        f.state.update(changed.copy())
        assertEquals(2, f.attempts.size)
    }

    @Test fun rejectedResizeCanRetryOnActivationWithoutAnotherGridEvent() {
        val f = Fixture()
        val changed = TerminalSize(118, 35)
        f.state.started(hello)
        f.state.setActive(true)
        f.admit = false
        f.state.update(changed)
        f.state.setActive(false)
        assertEquals(listOf(changed), f.attempts)
        assertTrue(f.accepted.isEmpty())

        f.admit = true
        f.state.setActive(true)

        assertEquals(listOf(changed, changed), f.attempts)
        assertEquals(listOf(changed), f.accepted)
        f.state.setActive(true)
        assertEquals(2, f.attempts.size)
    }

    @Test fun closingBeforeOrAfterStartPermanentlyDiscardsPendingGeometry() {
        for (startBeforeClose in listOf(false, true)) {
            val f = Fixture()
            f.state.setActive(true)
            if (startBeforeClose) f.state.started(hello)
            f.state.update(TerminalSize(96, 32))
            f.state.setActive(false)
            f.state.update(TerminalSize(120, 40))
            val attemptedBeforeClose = f.attempts.toList()
            val acceptedBeforeClose = f.accepted.toList()

            f.state.close()
            f.state.close()
            f.state.setActive(true)
            f.state.started(TerminalSize(60, 20))
            f.state.update(TerminalSize(144, 48))
            f.state.setActive(false)
            f.state.setActive(true)

            assertEquals(attemptedBeforeClose, f.attempts)
            assertEquals(acceptedBeforeClose, f.accepted)
        }
    }
}
