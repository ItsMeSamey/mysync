package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test

/** Actual-entry lifecycle predicates and asset-failure closure; not native keyboard/WebView proof. */
class TerminalInteractiveLifecycleTest {
    @Test fun inputAdmissionRequiresTheCurrentHostToBeBothResumedAndWindowFocused() {
        val state = TerminalEditorFocusState()
        val host = Any()
        state.attachHost(host)
        assertFalse(state.isHostActive(host))

        state.windowFocusChanged(host, true)
        assertFalse(state.isHostActive(host))
        state.resumeHost(host)
        assertTrue(state.isHostActive(host))

        state.windowFocusChanged(host, false)
        assertFalse(state.isHostActive(host))
        state.resumeHost(host)
        assertFalse(state.isHostActive(host))
        state.windowFocusChanged(host, true)
        assertTrue(state.isHostActive(host))
        assertFalse(state.isHostActive(Any()))
    }

    @Test fun alreadyQueuedInputRechecksPauseBeforeAnyRecomposition() {
        for (changingConfigurations in listOf(false, true)) {
            val state = TerminalEditorFocusState()
            val host = Any()
            state.attachHost(host)
            state.resumeHost(host)
            state.windowFocusChanged(host, true)
            val queuedAdmission = { state.isHostActive(host) }
            assertTrue(queuedAdmission())

            state.pauseHost(host, changingConfigurations)
            // Neither a Compose update nor a new host token is needed to revoke this entry.
            assertFalse(queuedAdmission())
            state.windowFocusChanged(host, true)
            assertFalse(queuedAdmission())
        }
    }

    @Test fun replacedHostCannotAdmitQueuedInputOrChangeTheNewHostsEligibility() {
        val state = TerminalEditorFocusState()
        val old = Any()
        state.attachHost(old)
        state.resumeHost(old)
        state.windowFocusChanged(old, true)
        val oldAdmission = { state.isHostActive(old) }
        assertTrue(oldAdmission())

        val current = Any()
        state.attachHost(current)
        assertFalse(oldAdmission())
        state.resumeHost(old)
        state.windowFocusChanged(old, true)
        assertFalse(oldAdmission())
        assertFalse(state.isHostActive(current))

        state.resumeHost(current)
        state.windowFocusChanged(current, true)
        assertTrue(state.isHostActive(current))
        state.pauseHost(old, changingConfigurations = false)
        state.windowFocusChanged(old, false)
        state.observe(old, Any(), true, true, true)
        assertTrue(state.isHostActive(current))
        assertFalse(oldAdmission())
    }

    @Test fun configurationEditingHandoffWaitsForTheNewHostWithoutReactivatingTheOldOne() {
        val state = TerminalEditorFocusState()
        val old = Any()
        val current = Any()
        val input = Any()
        state.attachHost(old)
        state.resumeHost(old)
        state.windowFocusChanged(old, true)
        state.observe(old, input, focused = true, imeVisible = true, eligible = true)
        state.pauseHost(old, changingConfigurations = true)
        assertFalse(state.isHostActive(old))

        state.attachHost(current)
        state.resumeHost(current)
        assertFalse(state.isHostActive(current))
        assertFalse(state.takeRestoration(current, input, eligible = true, ready = true))
        state.windowFocusChanged(current, true)
        assertTrue(state.isHostActive(current))
        assertFalse(state.isHostActive(old))
        assertFalse(state.takeRestoration(old, input, eligible = true, ready = true))
        assertTrue(state.takeRestoration(current, input, eligible = true, ready = true))
        assertFalse(state.takeRestoration(current, input, eligible = true, ready = true))
        assertTrue(state.isHostActive(current))
    }

    @Test fun requiredInputAssetLoadFailureClosesBeforeReportingAndRejectsQueuedReadiness() {
        val f = ViewFixture()
        val queuedReady = { f.lifecycle.ready() }
        f.lifecycle.loadFailed(TerminalViewLifecycle.INPUT_SCRIPT)
        queuedReady()
        f.lifecycle.timedOut()
        f.lifecycle.scriptFailed(TerminalViewLifecycle.INPUT_SCRIPT, true)
        assertFalse(f.lifecycle.transportConnected(true))
        assertFalse(f.lifecycle.outputReceived(1))
        assertFalse(f.lifecycle.ended())
        f.lifecycle.dispose()

        assertEquals(listOf("cancel", "close", "CLOSED", "failure"), f.events)
        assertEquals(listOf(TerminalViewFailure(TerminalViewFailureReason.LOAD, false)), f.failures)
        assertEquals(1, f.closes)
        assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
    }

    @Test fun inputScriptErrorsCloseLoadingOrActiveResourcesExactlyOnceButWarningsDoNot() {
        for (wasReady in listOf(false, true)) {
            val f = ViewFixture()
            f.lifecycle.scriptFailed(TerminalViewLifecycle.INPUT_SCRIPT, false)
            assertTrue(f.events.isEmpty())
            if (wasReady) {
                f.lifecycle.ready()
                assertTrue(f.lifecycle.transportConnected(true))
                assertTrue(f.lifecycle.outputReceived(1))
            }
            val beforeWarning = f.events.toList()
            f.lifecycle.scriptFailed(TerminalViewLifecycle.INPUT_SCRIPT, false)
            assertEquals(beforeWarning, f.events)

            f.lifecycle.scriptFailed(TerminalViewLifecycle.INPUT_SCRIPT, true)
            f.lifecycle.scriptFailed(TerminalViewLifecycle.INPUT_SCRIPT, true)
            f.lifecycle.loadFailed(TerminalViewLifecycle.INPUT_SCRIPT)
            f.lifecycle.ready()
            f.lifecycle.timedOut()
            assertFalse(f.lifecycle.transportConnected(true))
            assertFalse(f.lifecycle.outputReceived(1))
            assertFalse(f.lifecycle.ended())
            f.lifecycle.dispose()

            val expected = if (wasReady)
                listOf("cancel", "WAITING_FOR_OUTPUT", "connect", "ACTIVE", "close", "CLOSED", "failure")
            else listOf("cancel", "close", "CLOSED", "failure")
            assertEquals(expected, f.events)
            assertEquals(listOf(TerminalViewFailure(TerminalViewFailureReason.SCRIPT, wasReady)), f.failures)
            assertEquals(1, f.closes)
            assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
        }
    }

    private class ViewFixture {
        val events = mutableListOf<String>()
        val failures = mutableListOf<TerminalViewFailure>()
        var closes = 0
        val lifecycle = TerminalViewLifecycle(
            cancelTimeout = { events += "cancel" },
            connect = { events += "connect" },
            closeResources = { closes++; events += "close" },
            failed = {
                assertEquals("Resources must be closed before publishing failure", 1, closes)
                failures += it
                events += "failure"
            },
            statusChanged = { events += it.name },
        )
    }
}
