package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.ExecutorService
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

/** Screen ownership/recovery tests; no WebView, IME, socket or remote execution. */
class TerminalScreenPendingInputRecoveryTest {
    private val host = HostRecord(
        "service", "Shell", "account", "device", "Remote", "tunnel", "local-account",
    )

    private class Pane(val callbacks: TerminalPaneCallbacks) : TerminalPaneResource {
        var closes = 0
        var draft = ""
        val pendingEntries = mutableListOf<TerminalPendingInput>()
        var retainedDraft: String? = null
        private var ownsRawInput = false
        override val unsentCommand: String get() = draft
        override val pendingSnapshot: TerminalPendingSnapshot?
            get() = if (ownsRawInput) TerminalPendingSnapshot(pendingEntries, retainedDraft) else null

        fun retain(entries: List<TerminalPendingInput>, text: String? = null) {
            pendingEntries.clear()
            pendingEntries.addAll(entries)
            retainedDraft = text
            ownsRawInput = true
        }

        fun discardRawInput() {
            pendingEntries.clear()
            retainedDraft = null
            ownsRawInput = false
        }

        override fun start() = Unit
        override fun close() {
            closes++
            // Recovery must already own its copy before the retired pane clears its storage.
            discardRawInput()
            draft = ""
        }
    }

    private inner class Fixture : AutoCloseable {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val acquired = ConcurrentHashMap<String, LocalForward>()
        val released = ConcurrentLinkedQueue<LocalForward>()
        val panes = mutableMapOf<String, Pane>()
        private val sequence = AtomicInteger()
        val state = TerminalScreenState(
            open = { requested ->
                LocalForward(sequence.incrementAndGet().toString(), "127.0.0.1", 1234,
                    checkNotNull(requested.localAccountId)).also { acquired[it.id] = it }
            },
            release = { released.add(it) },
            dispatch = { callbacks.put(it) },
            createPane = { forward, events -> Pane(events).also { panes[forward.id] = it } },
        ).also { it.completeDiscovery(Result.success(listOf(host))) }

        // Observe termination of the actual owner, not just arrival of its completion callback.
        private val worker: ExecutorService = run {
            val ownerField = TerminalScreenState::class.java.getDeclaredField("connections")
            ownerField.isAccessible = true
            val owner = ownerField.get(state)
            val workerField = TerminalConnectionOwner::class.java.getDeclaredField("worker")
            workerField.isAccessible = true
            workerField.get(owner) as ExecutorService
        }

        fun takeCallback(): () -> Unit =
            callbacks.poll(5, TimeUnit.SECONDS) ?: error("Missing connection completion")

        fun deliver() = takeCallback().invoke()
        fun idle() { worker.submit {}.get(5, TimeUnit.SECONDS) }

        fun closedHistory(): Pane {
            assertTrue(state.connect(host))
            deliver()
            return panes.getValue("1").also {
                it.callbacks.established()
                it.callbacks.firstOutput()
                it.callbacks.ended(null)
            }
        }

        fun readyCandidate(history: String = "1"): Pane {
            assertTrue(state.reconnect(history))
            deliver()
            val candidate = checkNotNull(state.panes.value.candidate)
            return panes.getValue(candidate.id).also { it.callbacks.established() }
        }

        override fun close() {
            var failure: Throwable? = null
            fun cleanup(action: () -> Unit) {
                try { action() } catch (error: Throwable) {
                    val original = failure
                    if (original == null) failure = error else original.addSuppressed(error)
                }
            }
            cleanup { state.close() }
            cleanup { assertTrue("Owned connection worker did not terminate",
                worker.awaitTermination(5, TimeUnit.SECONDS)) }
            if (worker.isTerminated) cleanup {
                val actual = released.toList()
                assertEquals(acquired.keys.sorted(), actual.map { it.id }.sorted())
                actual.forEach { assertSame(acquired.getValue(it.id), it) }
                panes.values.forEach { assertEquals(1, it.closes) }
            }
            failure?.let { throw it }
        }
    }

    private fun pending(
        id: Long, action: TerminalInputAction, status: TerminalPendingStatus,
        retry: Boolean = false,
    ) = TerminalPendingInput(id, action, status, retry)

    @Test fun readyCandidateFailurePreservesExactInputBeforeRetiringItsOwner() {
        for (rendererFailure in listOf(false, true)) Fixture().use { f ->
            val old = f.closedHistory()
            val candidate = f.readyCandidate()
            val commit = TerminalInputAction.Commit("printf '\u2603'\r")
            val paste = TerminalInputAction.Paste("one\n two\r\nthree")
            val localDraft = "completed but unqueued \uD83D\uDE80"
            candidate.retain(listOf(
                pending(71, commit, TerminalPendingStatus.Dispatched),
                pending(72, paste, TerminalPendingStatus.Queued),
            ), localDraft)
            assertEquals("2", f.state.panes.value.displayed?.id)
            assertFalse(f.state.panes.value.displayedClosed)

            if (rendererFailure) candidate.callbacks.failed(
                TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            else candidate.callbacks.ended("closed before first output")
            f.idle()

            val recovered = checkNotNull(f.state.failedReconnectInput.value)
            assertEquals("2", recovered.candidateId)
            assertEquals(localDraft, recovered.snapshot.retainedDraft)
            assertEquals(listOf(71L, 72L), recovered.snapshot.entries.map { it.id })
            assertEquals(listOf(commit, paste), recovered.snapshot.entries.map { it.action })
            assertEquals(listOf(TerminalPendingStatus.Unknown, TerminalPendingStatus.Rejected),
                recovered.snapshot.entries.map { it.status })
            assertTrue(recovered.snapshot.entries.none { it.canRetry })
            assertFalse(recovered.snapshot.isEmpty)
            assertTrue(candidate.pendingEntries.isEmpty())
            assertNull(candidate.retainedDraft)
            assertEquals(1, candidate.closes)
            assertEquals(0, old.closes)
            assertSame(old, f.state.resource("1"))
            assertEquals("1", f.state.panes.value.displayed?.id)
            assertTrue(f.state.panes.value.displayedClosed)
            assertNull(f.state.failedReconnectDraft.value)
            repeat(2) { assertFalse(f.state.reconnect("1")) }
            assertEquals(setOf("1", "2"), f.acquired.keys)
            assertTrue(f.state.isCurrentRecoveredInput("1", recovered))
        }
    }

    @Test fun retainedDraftAloneBlocksCurrentAndDelayedReconnectUntilExplicitDiscard() {
        Fixture().use { f ->
            val old = f.closedHistory()
            val retained = "do not lose a completed local draft"
            old.retain(emptyList(), retained)
            assertFalse(checkNotNull(old.pendingSnapshot).isEmpty)
            assertFalse(f.state.reconnect("1"))
            assertEquals(setOf("1"), f.acquired.keys)
            assertNull(f.state.failedReconnectInput.value)

            old.discardRawInput()
            assertTrue(f.state.reconnect("1"))
            val completed = f.takeCallback()
            // The final source-owned admission must recheck even after a forward was acquired.
            old.retain(emptyList(), retained)
            completed()
            f.idle()
            assertEquals(setOf("1", "2"), f.acquired.keys)
            assertEquals(setOf("1"), f.panes.keys)
            assertNull(f.state.panes.value.candidate)
            assertFalse(f.state.loading.value)
            assertEquals(retained, checkNotNull(old.pendingSnapshot).retainedDraft)
            assertSame(old, f.state.resource("1"))
            assertEquals(listOf("1", "2"), f.released.map { it.id }.sorted())

            old.discardRawInput()
            val fresh = f.readyCandidate()
            assertEquals("3", f.state.panes.value.displayed?.id)
            assertNull(fresh.pendingSnapshot)
            assertEquals("", fresh.draft)
            assertNull(f.state.failedReconnectInput.value)
        }
    }

    @Test fun LegacyAndRawCandidateRecoveryNeedIndependentResolutionAndCloseClearsBoth() {
        for (rawFirst in listOf(false, true)) Fixture().use { f ->
            f.closedHistory()
            val candidate = f.readyCandidate()
            candidate.draft = "legacy draft"
            candidate.retain(emptyList(), "raw draft only")
            candidate.callbacks.ended(null)
            val raw = checkNotNull(f.state.failedReconnectInput.value)
            val legacy = checkNotNull(f.state.failedReconnectDraft.value)
            assertEquals("raw draft only", raw.snapshot.retainedDraft)
            assertTrue(raw.snapshot.entries.isEmpty())
            assertEquals("legacy draft", legacy.text)
            if (rawFirst) assertTrue(f.state.discardRecoveredInput("1", raw))
            else assertTrue(f.state.discardRecoveredDraft("1", legacy))
            assertFalse(f.state.reconnect("1"))
            if (rawFirst) assertTrue(f.state.discardRecoveredDraft("1", legacy))
            else assertTrue(f.state.discardRecoveredInput("1", raw))

            val fresh = f.readyCandidate()
            assertNull(fresh.pendingSnapshot)
            assertEquals("", fresh.draft)
            fresh.draft = "second legacy draft"
            fresh.retain(emptyList(), "second raw draft")
            fresh.callbacks.ended(null)
            val closing = checkNotNull(f.state.failedReconnectInput.value)
            assertNotNull(f.state.failedReconnectDraft.value)
            f.state.closeTerminal()
            f.state.closeTerminal()
            assertNull(f.state.failedReconnectInput.value)
            assertNull(f.state.failedReconnectDraft.value)
            assertFalse(f.state.discardRecoveredInput("1", closing))
            assertNull(f.state.selected.value)
            assertNull(f.state.panes.value.displayed)
        }
    }

    @Test fun staleCallbacksAndValueEqualRecordsCannotDiscardNewerRecovery() {
        Fixture().use { f ->
            f.closedHistory()
            val entries = listOf(
                pending(1, TerminalInputAction.Key("Enter", 13), TerminalPendingStatus.Unknown),
                pending(2, TerminalInputAction.Commit("keep"), TerminalPendingStatus.Rejected, true),
            )
            val first = f.readyCandidate()
            first.retain(entries)
            first.callbacks.ended("first failure")
            val old = checkNotNull(f.state.failedReconnectInput.value)
            assertEquals(entries.map { it.status }, old.snapshot.entries.map { it.status })
            assertTrue(old.snapshot.entries.none { it.canRetry })
            assertFalse(f.state.discardRecoveredInput("other", old))
            assertFalse(f.state.discardRecoveredInput("1",
                RecoveredTerminalPendingInput(old.candidateId, old.snapshot)))
            assertTrue(f.state.discardRecoveredInput("1", old))
            assertFalse(f.state.discardRecoveredInput("1", old))

            val fresh = f.readyCandidate()
            fresh.retain(entries)
            fresh.callbacks.ended("new failure")
            val current = checkNotNull(f.state.failedReconnectInput.value)
            assertEquals(old.snapshot, current.snapshot)
            assertNotSame(old, current)
            first.callbacks.established()
            first.callbacks.firstOutput()
            first.callbacks.ended("late failure")
            first.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertSame(current, f.state.failedReconnectInput.value)
            assertEquals("new failure", f.state.error.value)
            assertFalse(f.state.isCurrentRecoveredInput("1", old))
            assertFalse(f.state.discardRecoveredInput("1", old))
            assertTrue(f.state.isCurrentRecoveredInput("1", current))
            assertTrue(f.state.discardRecoveredInput("1", current))

            val empty = f.readyCandidate()
            empty.retain(emptyList(), "")
            empty.callbacks.ended(null)
            assertNull(f.state.failedReconnectInput.value)
            assertNull(f.state.failedReconnectDraft.value)
        }
    }

    @Test fun firstOutputKeepsTheRawOwnerAndItsPendingInputWithoutFailedCandidateRecovery() {
        Fixture().use { f ->
            val old = f.closedHistory()
            val candidate = f.readyCandidate()
            val snapshotAction = TerminalInputAction.Paste("retained paste")
            candidate.retain(listOf(pending(9, snapshotAction, TerminalPendingStatus.Unknown)))
            val retained = checkNotNull(candidate.pendingSnapshot)
            candidate.callbacks.firstOutput()
            candidate.callbacks.firstOutput()
            assertSame(candidate, f.state.resource("2"))
            assertEquals("2", f.state.panes.value.visible?.id)
            assertNull(f.state.panes.value.candidate)
            assertEquals(1, old.closes)
            assertEquals(0, candidate.closes)
            assertEquals(retained, candidate.pendingSnapshot)
            assertNull(f.state.failedReconnectInput.value)

            candidate.callbacks.ended(null)
            assertTrue(f.state.panes.value.displayedClosed)
            assertSame(candidate, f.state.resource("2"))
            assertEquals(retained, candidate.pendingSnapshot)
            assertFalse(f.state.reconnect("2"))
            assertNull(f.state.failedReconnectInput.value)
            candidate.discardRawInput()
            val fresh = f.readyCandidate("2")
            assertNull(fresh.pendingSnapshot)
            assertEquals("", fresh.draft)
            assertNull(f.state.failedReconnectInput.value)
        }
    }
}
