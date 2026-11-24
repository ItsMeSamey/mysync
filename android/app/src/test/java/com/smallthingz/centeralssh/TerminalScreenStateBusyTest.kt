package com.smallthingz.centeralssh

import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class TerminalScreenStateBusyTest {
    private val host = HostRecord(
        "service", "Shell", "account", "device", "Remote", "tunnel", "local-account",
    )

    private class OpenGate {
        val entered = CountDownLatch(1)
        val proceed = CountDownLatch(1)
    }

    private class Pane(val callbacks: TerminalPaneCallbacks) : TerminalPaneResource {
        var closes = 0
        val sent = mutableListOf<String>()
        val input = TerminalCommandInput(
            sendBytes = { sent += it.decodeToString(); true },
            endStream = { true },
        )
        override val unsentCommand: String get() = input.draft.text
        override fun start() = Unit
        override fun close() { closes++; input.close() }

        fun draft(value: String) {
            input.updateAvailability(true)
            assertTrue(input.edit(TextFieldValue(value)))
        }
    }

    private inner class Fixture : AutoCloseable {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val acquired = ConcurrentHashMap<String, LocalForward>()
        val released = ConcurrentLinkedQueue<LocalForward>()
        val panes = mutableMapOf<String, Pane>()
        private val gates = ConcurrentHashMap<Int, OpenGate>()
        private val sequence = AtomicInteger()
        val state = TerminalScreenState(
            open = { requested ->
                val ordinal = sequence.incrementAndGet()
                val forward = LocalForward(
                    ordinal.toString(), "127.0.0.1", 1234, checkNotNull(requested.localAccountId),
                )
                acquired[forward.id] = forward
                gates[ordinal]?.let { gate ->
                    gate.entered.countDown()
                    check(gate.proceed.await(5, TimeUnit.SECONDS)) { "Open gate was not released" }
                }
                forward
            },
            release = { released.add(it) },
            dispatch = { callbacks.put(it) },
            createPane = { forward, events ->
                Pane(events).also { panes[forward.id] = it }
            },
        ).also { it.completeDiscovery(Result.success(listOf(host))) }

        // Join the real owned executor; a callback/release latch alone does not prove closure.
        private val worker: ExecutorService = run {
            val ownerField = TerminalScreenState::class.java.getDeclaredField("connections")
            ownerField.isAccessible = true
            val owner = ownerField.get(state)
            val workerField = TerminalConnectionOwner::class.java.getDeclaredField("worker")
            workerField.isAccessible = true
            workerField.get(owner) as ExecutorService
        }

        fun blockOpen(ordinal: Int): OpenGate = OpenGate().also {
            check(gates.putIfAbsent(ordinal, it) == null)
        }

        fun waitForOpen(gate: OpenGate) {
            assertTrue("Owned open did not enter", gate.entered.await(5, TimeUnit.SECONDS))
        }

        fun takeCallback(): () -> Unit =
            callbacks.poll(5, TimeUnit.SECONDS) ?: error("Missing owner completion")

        fun deliver() = takeCallback().invoke()

        fun idle() {
            worker.submit {}.get(5, TimeUnit.SECONDS)
        }

        fun assertReleased(vararg ids: String) {
            val actual = released.toList()
            assertEquals(ids.sorted(), actual.map { it.id }.sorted())
            actual.forEach { assertSame(acquired.getValue(it.id), it) }
        }

        fun connected(): Pane {
            assertTrue(state.connect(host))
            deliver()
            return panes.getValue("1")
        }

        override fun close() {
            try {
                state.close()
            } finally {
                gates.values.forEach { it.proceed.countDown() }
                assertTrue("Owned connection worker did not terminate",
                    worker.awaitTermination(5, TimeUnit.SECONDS))
            }
            // All acquired resources must be released exactly once, including late opens.
            assertReleased(*acquired.keys.toTypedArray())
            panes.values.forEach { assertEquals(1, it.closes) }
        }
    }

    @Test fun blockedInitialOpenIsRetiredAndItsLateForwardReleasedExactlyOnce() {
        Fixture().use { f ->
            val gate = f.blockOpen(1)
            assertTrue(f.state.connect(host))
            f.waitForOpen(gate)
            assertTrue(f.state.loading.value)

            f.state.suspendPendingOpen()
            f.state.suspendPendingOpen()
            assertFalse(f.state.loading.value)
            assertNull(f.state.selected.value)
            assertNull(f.state.panes.value.displayed)
            assertNull(f.state.feedbackError)

            gate.proceed.countDown()
            f.idle()

            f.assertReleased("1")
            assertTrue(f.callbacks.isEmpty())
            assertTrue(f.panes.isEmpty())
            assertNull(f.state.panes.value.displayed)
            assertEquals(listOf(host), f.state.hosts.value)
        }
    }

    @Test fun acquiredInitialOpenQueuedForUiCannotCommitAfterSuspension() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host))
            val queuedSuccess = f.takeCallback()
            assertEquals(setOf("1"), f.acquired.keys)
            assertTrue(f.panes.isEmpty())

            f.state.suspendPendingOpen()
            queuedSuccess()
            f.idle()

            f.assertReleased("1")
            assertTrue(f.panes.isEmpty())
            assertNull(f.state.selected.value)
            assertNull(f.state.panes.value.displayed)
            assertFalse(f.state.loading.value)
            assertNull(f.state.feedbackError)
            assertTrue(f.callbacks.isEmpty())
        }
    }

    @Test fun blockedReconnectRetainsTheExactEndedTranscriptAndDraft() {
        Fixture().use { f ->
            val old = f.connected()
            old.callbacks.established()
            old.callbacks.firstOutput()
            old.draft("old unsent command")
            old.callbacks.ended(null)
            f.idle()
            f.assertReleased("1")
            val transcript = f.state.panes.value
            val gate = f.blockOpen(2)
            assertTrue(f.state.reconnect("1"))
            f.waitForOpen(gate)

            f.state.suspendPendingOpen()
            gate.proceed.countDown()
            f.idle()

            f.assertReleased("1", "2")
            assertSame(transcript, f.state.panes.value)
            assertSame(old, f.state.resource("1"))
            assertEquals("old unsent command", old.input.draft.text)
            assertEquals(0, old.closes)
            assertEquals(host, f.state.selected.value)
            assertFalse(f.state.loading.value)
            assertTrue(f.state.panes.value.displayedClosed)
            assertNull(f.state.feedbackError)
            assertNull(f.state.failedReconnectDraft.value)
            assertEquals(setOf("1"), f.panes.keys)
            assertTrue(f.callbacks.isEmpty())
            assertTrue(old.sent.isEmpty())
        }
    }

    @Test fun unreadyReconnectIsRetiredAndLateEventsCannotReplaceOldTranscript() {
        Fixture().use { f ->
            val old = f.connected()
            old.callbacks.established()
            old.callbacks.firstOutput()
            old.draft("preserve this draft")
            old.callbacks.ended(null)
            assertTrue(f.state.reconnect("1"))
            f.deliver()
            val candidate = f.panes.getValue("2")
            assertFalse(f.state.panes.value.candidateReady)
            assertEquals("1", f.state.panes.value.displayed?.id)

            f.state.suspendPendingOpen()
            f.idle()
            val retained = f.state.panes.value
            assertNull(retained.candidate)
            assertTrue(retained.displayedClosed)
            assertSame(old, f.state.resource("1"))
            assertEquals(0, old.closes)
            assertEquals(1, candidate.closes)
            f.assertReleased("1", "2")

            candidate.callbacks.established()
            candidate.callbacks.firstOutput()
            candidate.callbacks.ended("late closure")
            candidate.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            f.state.suspendPendingOpen()
            f.idle()

            assertSame(retained, f.state.panes.value)
            assertSame(old, f.state.resource("1"))
            assertEquals("preserve this draft", old.input.draft.text)
            assertEquals(host, f.state.selected.value)
            assertFalse(f.state.loading.value)
            assertNull(f.state.feedbackError)
            assertNull(f.state.failedReconnectDraft.value)
            assertEquals(0, old.closes)
            assertEquals(1, candidate.closes)
            assertTrue(old.sent.isEmpty())
            assertTrue(candidate.sent.isEmpty())
            f.assertReleased("1", "2")
        }
    }

    @Test fun readySilentCandidateAndBothDraftsSurviveSuspension() {
        Fixture().use { f ->
            val old = f.connected()
            old.callbacks.established()
            old.callbacks.firstOutput()
            old.draft("old draft")
            old.callbacks.ended(null)
            assertTrue(f.state.reconnect("1"))
            f.deliver()
            val candidate = f.panes.getValue("2")
            candidate.callbacks.established()
            candidate.draft("new draft")
            val displayed = f.state.panes.value
            assertTrue(displayed.candidateReady)
            assertEquals("2", displayed.displayed?.id)
            assertEquals("1", displayed.visible?.id)

            f.state.suspendPendingOpen()
            f.state.suspendPendingOpen()
            f.idle()

            assertSame(displayed, f.state.panes.value)
            assertSame(old, f.state.resource("1"))
            assertSame(candidate, f.state.resource("2"))
            assertEquals("old draft", old.input.draft.text)
            assertEquals("new draft", candidate.input.draft.text)
            assertEquals(0, old.closes)
            assertEquals(0, candidate.closes)
            assertFalse(f.state.loading.value)
            assertNull(f.state.feedbackError)
            assertNull(f.state.failedReconnectDraft.value)
            assertTrue(old.sent.isEmpty())
            assertTrue(candidate.sent.isEmpty())
            f.assertReleased("1")
        }
    }

    @Test fun establishedDisplayedPaneAndDraftAreNotDisconnected() {
        Fixture().use { f ->
            val established = f.connected()
            established.callbacks.established()
            established.callbacks.firstOutput()
            established.draft("keep my command")
            val displayed = f.state.panes.value

            f.state.suspendPendingOpen()
            f.idle()

            assertSame(displayed, f.state.panes.value)
            assertSame(established, f.state.resource("1"))
            assertEquals("keep my command", established.input.draft.text)
            assertEquals(host, f.state.selected.value)
            assertFalse(f.state.loading.value)
            assertFalse(f.state.panes.value.displayedClosed)
            assertEquals(0, established.closes)
            assertNull(f.state.feedbackError)
            assertTrue(established.sent.isEmpty())
            f.assertReleased()
        }
    }
}
