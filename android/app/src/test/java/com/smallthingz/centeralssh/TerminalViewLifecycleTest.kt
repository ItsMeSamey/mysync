package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test

class TerminalViewLifecycleTest {
    private class Fixture {
        val events = mutableListOf<String>()
        val failures = mutableListOf<TerminalViewFailure>()
        val statuses = mutableListOf<TerminalViewStatus>()
        var firstOutputs = 0
        val lifecycle = TerminalViewLifecycle(
            cancelTimeout = { events.add("cancel") },
            connect = { events.add("connect") },
            closeResources = { events.add("close") },
            failed = { failures.add(it); events.add("failure") },
            statusChanged = { statuses.add(it) },
            firstOutput = { firstOutputs++ },
        )
        // A real Handler may already have dequeued a runnable when removal occurs.
        val queuedTimeout = { lifecycle.timedOut() }
    }

    @Test
    fun readinessStartsTransportOnceAndAnAlreadyQueuedTimeoutCannotFailIt() {
        val f = Fixture()
        f.lifecycle.ready()
        f.queuedTimeout()
        f.lifecycle.ready()
        assertEquals(listOf("cancel", "connect"), f.events)
        assertTrue(f.failures.isEmpty())
        f.lifecycle.dispose()
        assertEquals(listOf("cancel", "connect", "close"), f.events)
    }

    @Test
    fun timeoutClosesBeforeReportingAndRejectsLateReadiness() {
        val f = Fixture()
        f.queuedTimeout()
        f.lifecycle.ready()
        f.queuedTimeout()
        f.lifecycle.dispose()
        assertEquals(listOf("cancel", "close", "failure"), f.events)
        assertEquals(listOf(TerminalViewFailure(TerminalViewFailureReason.TIMEOUT, false)), f.failures)
        assertTrue(f.failures.single().message.contains("did not become ready"))
    }

    @Test
    fun requiredAssetFailureWinsOverQueuedReadinessWithoutConnecting() {
        for (asset in listOf(
            TerminalViewLifecycle.PAGE,
            TerminalViewLifecycle.SCRIPT,
            TerminalViewLifecycle.RESIZE_SCRIPT,
            TerminalViewLifecycle.STYLE,
        )) {
            val f = Fixture()
            f.lifecycle.loadFailed(asset)
            f.lifecycle.ready()
            f.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
            f.queuedTimeout()
            assertEquals(listOf("cancel", "close", "failure"), f.events)
            assertEquals(TerminalViewFailureReason.LOAD, f.failures.single().reason)
        }
    }

    @Test
    fun scriptFailureBeforeAndAfterReadinessReportsTheCorrectPhaseOnce() {
        val loading = Fixture()
        loading.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        loading.lifecycle.ready()
        assertEquals(listOf("cancel", "close", "failure"), loading.events)
        assertEquals("The terminal could not initialize. Tap Reconnect to try again.", loading.failures.single().message)

        val ready = Fixture()
        ready.lifecycle.ready()
        ready.lifecycle.scriptFailed(TerminalViewLifecycle.SCRIPT, true)
        ready.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        ready.queuedTimeout()
        assertFalse(ready.lifecycle.ended())
        assertEquals(listOf("cancel", "connect", "close", "failure"), ready.events)
        assertEquals("The terminal stopped working. Tap Reconnect to try again.", ready.failures.single().message)
    }

    @Test
    fun resizeScriptFailureStopsLoadingOrActiveOutputExactlyOnce() {
        for (wasReady in listOf(false, true)) {
            val f = Fixture()
            if (wasReady) {
                f.lifecycle.ready()
                assertTrue(f.lifecycle.outputReceived(1))
            }

            f.lifecycle.scriptFailed(TerminalViewLifecycle.RESIZE_SCRIPT, true)
            f.lifecycle.scriptFailed(TerminalViewLifecycle.RESIZE_SCRIPT, true)
            f.lifecycle.ready()
            f.queuedTimeout()
            assertFalse(f.lifecycle.outputReceived(1))
            assertFalse(f.lifecycle.ended())
            f.lifecycle.dispose()

            val expected = if (wasReady) listOf("cancel", "connect", "close", "failure")
                else listOf("cancel", "close", "failure")
            assertEquals(expected, f.events)
            assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
            assertEquals(
                listOf(TerminalViewFailure(TerminalViewFailureReason.SCRIPT, wasReady)),
                f.failures,
            )
        }
    }

    @Test
    fun disposalRejectsEveryQueuedCallbackWithoutPublishingFailure() {
        val f = Fixture()
        f.lifecycle.dispose()
        f.lifecycle.ready()
        f.lifecycle.loadFailed(TerminalViewLifecycle.PAGE)
        f.lifecycle.scriptFailed(TerminalViewLifecycle.SCRIPT, true)
        f.lifecycle.scriptFailed(TerminalViewLifecycle.RESIZE_SCRIPT, true)
        f.queuedTimeout()
        assertFalse(f.lifecycle.ended())
        f.lifecycle.dispose()
        assertEquals(listOf("cancel", "close"), f.events)
        assertTrue(f.failures.isEmpty())
    }

    @Test
    fun normalEofWinsOverLateScriptErrorAndPreservesTheExistingCloseRoute() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.ended())
        f.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        f.queuedTimeout()
        assertFalse(f.lifecycle.ended())
        f.lifecycle.dispose()
        assertEquals(listOf("cancel", "connect", "close"), f.events)
        assertTrue(f.failures.isEmpty())
    }

    @Test
    fun onlyKnownAssetErrorsAreAcceptedAndMessagesContainNoUntrustedContent() {
        val f = Fixture()
        val secret = "private-output-and-credential-marker"
        f.lifecycle.loadFailed("https://example.invalid/$secret")
        f.lifecycle.scriptFailed("https://example.invalid/$secret", true)
        f.lifecycle.scriptFailed(null, true)
        f.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, false)
        f.lifecycle.scriptFailed(TerminalViewLifecycle.STYLE, true)
        f.lifecycle.scriptFailed(TerminalViewLifecycle.RESIZE_SCRIPT, false)
        assertTrue(f.events.isEmpty())
        f.lifecycle.ready()
        f.lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        assertEquals(1, f.failures.size)
        assertEquals(TerminalViewFailureReason.SCRIPT, f.failures.single().reason)
        assertFalse(f.failures.single().message.contains(secret))
        assertFalse(f.failures.single().message.contains("file:"))
    }

    @Test
    fun failureIsTerminalBeforeTheNativeCallbackCanReenterOrDispose() {
        val events = mutableListOf<String>()
        lateinit var lifecycle: TerminalViewLifecycle
        lifecycle = TerminalViewLifecycle(
            cancelTimeout = { events.add("cancel") },
            connect = { fail("Failure callback resurrected the transport") },
            closeResources = { events.add("close") },
            failed = {
                events.add("failure")
                lifecycle.ready()
                assertFalse(lifecycle.ended())
                lifecycle.dispose()
            },
        )
        lifecycle.loadFailed(TerminalViewLifecycle.PAGE)
        assertEquals(listOf("cancel", "close", "failure"), events)
    }

    @Test
    fun readinessWaitsForNonemptyRemoteOutputWithoutAnOutputTimeout() {
        val f = Fixture()
        assertEquals(TerminalViewStatus.STARTING, f.lifecycle.status)
        assertFalse(f.lifecycle.outputReceived(1))
        assertTrue(f.statuses.isEmpty())

        f.lifecycle.ready()
        assertFalse(f.lifecycle.outputReceived(0))
        assertFalse(f.lifecycle.outputReceived(-1))
        f.queuedTimeout()
        assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, f.lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT), f.statuses)
        assertTrue(f.failures.isEmpty())

        assertTrue(f.lifecycle.outputReceived(1))
        assertTrue(f.lifecycle.outputReceived(4096))
        assertFalse(f.lifecycle.outputReceived(0))
        f.queuedTimeout()
        assertEquals(TerminalViewStatus.ACTIVE, f.lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT, TerminalViewStatus.ACTIVE), f.statuses)
        assertEquals(listOf("cancel", "connect"), f.events)
        f.lifecycle.dispose()
    }

    @Test
    fun eofBeforeOutputClearsWaitingAndRejectsQueuedOutput() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.ended())
        assertFalse(f.lifecycle.outputReceived(4096))
        f.lifecycle.ready()
        f.queuedTimeout()
        assertFalse(f.lifecycle.ended())
        assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT, TerminalViewStatus.CLOSED), f.statuses)
        assertEquals(listOf("cancel", "connect", "close"), f.events)
        assertTrue(f.failures.isEmpty())
    }

    @Test
    fun scriptFailureClosesOutputBeforePublishingClosedAndRejectsLateOutput() {
        val events = mutableListOf<String>()
        val lifecycle = TerminalViewLifecycle(
            cancelTimeout = { events.add("cancel") },
            connect = { events.add("connect") },
            closeResources = { events.add("close") },
            failed = { events.add("failure") },
            statusChanged = { events.add(it.name) },
        )
        lifecycle.ready()
        assertTrue(lifecycle.outputReceived(1))
        lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        assertFalse(lifecycle.outputReceived(2))
        assertFalse(lifecycle.ended())
        lifecycle.dispose()
        assertEquals(
            listOf("cancel", "WAITING_FOR_OUTPUT", "connect", "ACTIVE", "close", "CLOSED", "failure"),
            events,
        )
    }

    @Test
    fun disposalFromEveryDisplayStatusIsSilentAndAbsorbsQueuedCallbacks() {
        for (stage in 0..2) {
            val f = Fixture()
            if (stage >= 1) f.lifecycle.ready()
            if (stage >= 2) assertTrue(f.lifecycle.outputReceived(1))
            val previousStatuses = f.statuses.toList()

            f.lifecycle.dispose()
            f.lifecycle.ready()
            assertFalse(f.lifecycle.outputReceived(1))
            f.lifecycle.loadFailed(TerminalViewLifecycle.PAGE)
            f.lifecycle.scriptFailed(TerminalViewLifecycle.SCRIPT, true)
            f.queuedTimeout()
            assertFalse(f.lifecycle.ended())
            f.lifecycle.dispose()

            assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
            assertEquals(previousStatuses, f.statuses)
            assertEquals(1, f.events.count { it == "close" })
            assertTrue(f.failures.isEmpty())
        }
    }

    @Test
    fun waitingObserverCanDisposeWithoutStartingTransport() {
        val events = mutableListOf<String>()
        lateinit var lifecycle: TerminalViewLifecycle
        lifecycle = TerminalViewLifecycle(
            cancelTimeout = { events.add("cancel") },
            connect = { fail("Disposed status observer started transport") },
            closeResources = { events.add("close") },
            failed = { fail("Disposed lifecycle reported failure") },
            statusChanged = {
                assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, it)
                lifecycle.dispose()
            },
        )
        lifecycle.ready()
        assertEquals(TerminalViewStatus.CLOSED, lifecycle.status)
        assertEquals(listOf("cancel", "close"), events)
        assertFalse(lifecycle.outputReceived(1))
    }

    @Test
    fun activeObserverDisposalRejectsDeliveryIntoTheDisposedView() {
        var closes = 0
        lateinit var lifecycle: TerminalViewLifecycle
        lifecycle = TerminalViewLifecycle(
            cancelTimeout = {},
            connect = {},
            closeResources = { closes++ },
            failed = { fail("Disposed lifecycle reported failure") },
            statusChanged = { if (it == TerminalViewStatus.ACTIVE) lifecycle.dispose() },
            firstOutput = { fail("Disposed view committed a first output") },
        )
        lifecycle.ready()
        assertFalse(lifecycle.outputReceived(1))
        assertEquals(TerminalViewStatus.CLOSED, lifecycle.status)
        assertFalse(lifecycle.outputReceived(1))
        assertEquals(1, closes)
    }

    @Test
    fun synchronousOutputDuringConnectIsNotOverwrittenByWaiting() {
        val statuses = mutableListOf<TerminalViewStatus>()
        lateinit var lifecycle: TerminalViewLifecycle
        lifecycle = TerminalViewLifecycle(
            cancelTimeout = {},
            connect = { assertTrue(lifecycle.outputReceived(1)) },
            closeResources = {},
            failed = { fail("Unexpected view failure") },
            statusChanged = { statuses.add(it) },
        )
        lifecycle.ready()
        assertEquals(TerminalViewStatus.ACTIVE, lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT, TerminalViewStatus.ACTIVE), statuses)
        lifecycle.dispose()
    }

    @Test
    fun establishmentRequiresReadyViewAndDoesNotWaitForRemoteOutput() {
        val f = Fixture()
        assertFalse(f.lifecycle.transportConnected(true))
        assertEquals(TerminalViewStatus.STARTING, f.lifecycle.status)

        f.lifecycle.ready()
        assertTrue(f.lifecycle.transportConnected(true))
        assertFalse(f.lifecycle.transportConnected(true))
        assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, f.lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT), f.statuses)
        f.queuedTimeout()
        assertTrue(f.failures.isEmpty())
        f.lifecycle.dispose()
    }

    @Test
    fun queuedEstablishmentCannotPromoteFailedEndedOrDisposedView() {
        for (ending in 0..2) {
            val f = Fixture()
            f.lifecycle.ready()
            when (ending) {
                0 -> f.lifecycle.loadFailed(TerminalViewLifecycle.SCRIPT)
                1 -> assertTrue(f.lifecycle.ended())
                else -> f.lifecycle.dispose()
            }
            assertFalse(f.lifecycle.transportConnected(true))
            assertFalse(f.lifecycle.outputReceived(1))
            f.lifecycle.ready()
            assertFalse(f.lifecycle.transportConnected(true))
            assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
            f.lifecycle.dispose()
            assertEquals(1, f.events.count { it == "close" })
        }
    }

    @Test
    fun establishedThenImmediateEofUsesOneCloseAndNeverReestablishes() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.transportConnected(true))
        assertTrue(f.lifecycle.ended())
        assertFalse(f.lifecycle.transportConnected(true))
        assertFalse(f.lifecycle.ended())
        assertEquals(listOf("cancel", "connect", "close"), f.events)
        assertTrue(f.failures.isEmpty())
        f.lifecycle.dispose()
    }

    @Test
    fun readinessDeliveryRejectsASocketAlreadyKnownClosed() {
        val f = Fixture()
        f.lifecycle.ready()
        assertFalse(f.lifecycle.transportConnected(false))
        assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, f.lifecycle.status)
        assertEquals(listOf(TerminalViewStatus.WAITING_FOR_OUTPUT), f.statuses)
        assertTrue(f.lifecycle.ended())
        assertFalse(f.lifecycle.transportConnected(true))
        assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
        f.lifecycle.dispose()
    }

    @Test
    fun localEstablishmentThenEofWithoutOutputNeverCommitsHistory() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.transportConnected(true))
        assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, f.lifecycle.status)
        assertEquals(0, f.firstOutputs)

        assertTrue(f.lifecycle.ended())
        assertFalse(f.lifecycle.outputReceived(1))
        assertEquals(0, f.firstOutputs)
        assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
        f.lifecycle.dispose()
    }

    @Test
    fun onlyFirstPositiveRemoteChunkCommitsHistoryOnce() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.transportConnected(true))
        assertFalse(f.lifecycle.outputReceived(0))
        assertFalse(f.lifecycle.outputReceived(-1))
        assertEquals(0, f.firstOutputs)

        assertTrue(f.lifecycle.outputReceived(1))
        assertEquals(1, f.firstOutputs)
        assertEquals(TerminalViewStatus.ACTIVE, f.lifecycle.status)
        assertTrue(f.lifecycle.outputReceived(4096))
        assertEquals(1, f.firstOutputs)
        assertTrue(f.lifecycle.ended())
        assertFalse(f.lifecycle.outputReceived(1))
        assertEquals(1, f.firstOutputs)
        f.lifecycle.dispose()
    }

    @Test
    fun firstOutputObserverDisposalRejectsDeliveryAndCannotCommitAgain() {
        var commits = 0
        var closes = 0
        lateinit var lifecycle: TerminalViewLifecycle
        lifecycle = TerminalViewLifecycle(
            cancelTimeout = {},
            connect = {},
            closeResources = { closes++ },
            failed = { fail("Disposed lifecycle reported failure") },
            firstOutput = {
                commits++
                assertEquals(TerminalViewStatus.ACTIVE, lifecycle.status)
                lifecycle.dispose()
            },
        )
        lifecycle.ready()
        assertFalse(lifecycle.outputReceived(1))
        assertEquals(1, commits)
        assertEquals(1, closes)
        assertEquals(TerminalViewStatus.CLOSED, lifecycle.status)
        assertFalse(lifecycle.outputReceived(1))
        assertEquals(1, commits)
    }

    @Test
    fun rendererLossClosesBeforeFailureAndRejectsQueuedReadinessAndOutput() {
        for (ready in listOf(false, true)) {
            val f = Fixture()
            if (ready) f.lifecycle.ready()
            f.lifecycle.rendererGone()
            f.lifecycle.ready()
            f.lifecycle.rendererGone()
            f.queuedTimeout()
            assertFalse(f.lifecycle.outputReceived(1))
            assertFalse(f.lifecycle.transportConnected(true))
            assertFalse(f.lifecycle.ended())
            assertEquals(1, f.events.count { it == "close" })
            assertEquals(1, f.failures.size)
            assertEquals(TerminalViewFailureReason.RENDERER, f.failures.single().reason)
            assertTrue(f.events.indexOf("close") < f.events.indexOf("failure"))
            assertEquals(TerminalViewStatus.CLOSED, f.lifecycle.status)
            f.lifecycle.dispose()
            assertEquals(1, f.events.count { it == "close" })
        }
    }

    @Test
    fun rendererLossAfterEofReportsLostHistoryWithoutClosingTransportAgain() {
        val f = Fixture()
        f.lifecycle.ready()
        assertTrue(f.lifecycle.ended())
        f.lifecycle.rendererGone()
        f.lifecycle.rendererGone()
        assertEquals(1, f.events.count { it == "close" })
        assertEquals(TerminalViewFailureReason.RENDERER, f.failures.single().reason)
        assertFalse(f.lifecycle.outputReceived(1))
        f.lifecycle.dispose()
    }

    @Test
    fun disposedPaneIgnoresRendererLossWithoutPublishingAnotherFailure() {
        val f = Fixture()
        f.lifecycle.ready()
        f.lifecycle.dispose()
        f.lifecycle.rendererGone()
        assertTrue(f.failures.isEmpty())
        assertEquals(1, f.events.count { it == "close" })
    }
}
