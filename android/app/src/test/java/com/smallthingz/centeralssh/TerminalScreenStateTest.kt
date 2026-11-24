package com.smallthingz.centeralssh

import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

class TerminalScreenStateTest {
    private val host = HostRecord("service", "Shell", "account", "device", "Remote", "tunnel", "local-account-a")
    private class Pane(val callbacks: TerminalPaneCallbacks, private val failStartup: Boolean) : TerminalPaneResource {
        var closes = 0
        val sent = mutableListOf<String>()
        val commandInput = TerminalCommandInput(
            sendBytes = { sent += it.decodeToString(); true },
            endStream = { true },
        )
        override val unsentCommand: String get() = commandInput.draft.text
        override fun close() { closes++; commandInput.close() }
        override fun start() {
            if (failStartup) callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.LOAD, false))
        }
    }
    private inner class Fixture(
        private val failRelease: Boolean = false,
        discoverInitially: Boolean = true,
    ) : AutoCloseable {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val releases = LinkedBlockingQueue<LocalForward>()
        val acquired = java.util.concurrent.ConcurrentHashMap<String, LocalForward>()
        val panes = mutableMapOf<String, Pane>()
        private var nextId = 0
        var failNextStart = false
        val state = TerminalScreenState(
            open = { requested ->
                LocalForward((++nextId).toString(), "127.0.0.1", 1234, checkNotNull(requested.localAccountId))
                    .also { acquired[it.id] = it }
            },
            release = {
                assertSame(acquired[it.id], it)
                releases.put(it)
                if (failRelease) error("release ${it.id} failed")
            },
            dispatch = { callbacks.put(it) },
            createPane = { forward, events -> Pane(events, failNextStart).also {
                failNextStart = false
                panes[forward.id] = it
            } },
        ).also { if (discoverInitially) it.completeDiscovery(Result.success(listOf(host))) }
        fun deliver() { (callbacks.poll(2, TimeUnit.SECONDS) ?: error("Missing owner callback"))() }
        override fun close() = state.close()
    }

    @Test
    fun discoveryRecoveryPreservesCleanupWarningsBeforeAndDuringRefresh() {
        for (failureBeforeRefresh in listOf(true, false)) {
            Fixture(failRelease = true).use { f ->
                assertTrue(f.state.connect(host)); f.deliver()
                val old = f.panes.getValue("1")
                f.state.closeTerminal()
                val closeFailure = f.callbacks.poll(2, TimeUnit.SECONDS) ?: error("Missing release failure")
                assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
                if (failureBeforeRefresh) closeFailure()

                f.state.beginDiscovery()
                assertTrue(f.state.loading.value)
                if (!failureBeforeRefresh) closeFailure()
                val cleanupNotice = checkNotNull(f.state.error.value)
                assertTrue(cleanupNotice.startsWith("Remote cleanup could not be confirmed."))
                assertEquals(cleanupNotice, f.state.feedbackError)

                f.state.completeDiscovery(Result.failure(IllegalStateException("Discovery unavailable")))
                assertEquals("Discovery unavailable", f.state.discoveryError.value)
                assertEquals(cleanupNotice, f.state.error.value)
                assertEquals("$cleanupNotice\n\nDiscovery unavailable", f.state.feedbackError)
                assertFalse(f.state.loading.value)
                assertNull(f.state.selected.value)
                assertNull(f.state.panes.value.displayed)
                assertEquals(1, old.closes)

                f.state.beginDiscovery()
                f.state.completeDiscovery(Result.failure(IllegalStateException(cleanupNotice)))
                assertEquals(cleanupNotice, f.state.discoveryError.value)
                assertEquals(cleanupNotice, f.state.error.value)
                assertEquals(cleanupNotice, f.state.feedbackError)

                val other = host.copy(serviceId = "other", name = "Other shell")
                f.state.beginDiscovery()
                assertNull(f.state.discoveryError.value)
                assertEquals(cleanupNotice, f.state.feedbackError)
                f.state.completeDiscovery(Result.success(listOf(other)))
                assertEquals(listOf(other), f.state.hosts.value)
                assertNull(f.state.discoveryError.value)
                assertEquals(cleanupNotice, f.state.feedbackError)
                assertEquals(setOf("1"), f.acquired.keys)
                assertTrue(f.releases.isEmpty())

                // Failed refresh preserves the cleanup warning and cannot reopen a cached row.
                f.state.beginDiscovery()
                f.state.completeDiscovery(Result.failure(IllegalStateException("Another discovery failure")))
                assertFalse(f.state.connect(other))
                assertEquals(setOf("1"), f.acquired.keys)
                assertEquals(cleanupNotice, f.state.error.value)
                assertEquals("Another discovery failure", f.state.discoveryError.value)
                // After discovery recovers, a new connection owns feedback and is not a cleanup retry.
                f.state.beginDiscovery()
                f.state.completeDiscovery(Result.success(listOf(other)))
                assertEquals(cleanupNotice, f.state.feedbackError)
                assertTrue(f.state.connect(other)); f.deliver()
                assertEquals(other, f.state.selected.value)
                assertNull(f.state.error.value)
                assertNull(f.state.discoveryError.value)
                assertNull(f.state.feedbackError)
                assertEquals(setOf("1", "2"), f.acquired.keys)
                assertTrue(f.releases.isEmpty())
            }
        }

        // Discovery-only failures still disappear on retry and successful discovery.
        Fixture().use { f ->
            f.state.beginDiscovery()
            f.state.completeDiscovery(Result.failure(IllegalStateException("Discovery unavailable")))
            assertNull(f.state.error.value)
            assertEquals("Discovery unavailable", f.state.feedbackError)
            f.state.beginDiscovery()
            assertNull(f.state.feedbackError)
            f.state.completeDiscovery(Result.success(listOf(host)))
            assertEquals(listOf(host), f.state.hosts.value)
            assertFalse(f.state.loading.value)
            assertNull(f.state.feedbackError)
            assertTrue(f.acquired.isEmpty())
            assertTrue(f.releases.isEmpty())
        }
    }

    @Test
    fun failedDiscoveryBlocksCachedConnectAfterFeedbackClearsUntilSuccessfulRefresh() {
        Fixture(discoverInitially = false).use { f ->
            assertFalse(f.state.canConnect)
            f.state.clearFeedback()
            assertFalse(f.state.connect(host))
            f.state.beginDiscovery()
            f.state.completeDiscovery(Result.success(listOf(host)))
            assertTrue(f.state.canConnect)
            val queuedConnect = { f.state.connect(host) }

            f.state.beginDiscovery()
            assertFalse(f.state.canConnect)
            assertFalse(queuedConnect())
            f.state.completeDiscovery(Result.failure(IllegalStateException("Discovery unavailable")))
            assertEquals(listOf(host), f.state.hosts.value)
            assertFalse(f.state.loading.value)
            assertFalse(f.state.canConnect)
            assertFalse(queuedConnect())
            f.state.clearFeedback()
            assertNull(f.state.feedbackError)
            assertFalse(f.state.canConnect)
            assertFalse(queuedConnect())
            assertNull(f.state.selected.value)
            assertNull(f.state.panes.value.displayed)
            assertTrue(f.acquired.isEmpty())
            assertTrue(f.callbacks.isEmpty())

            f.state.beginDiscovery()
            assertFalse(f.state.canConnect)
            assertFalse(queuedConnect())
            f.state.completeDiscovery(Result.success(listOf(host)))
            assertTrue(f.state.canConnect)
            assertTrue(f.state.connect(host))
            f.deliver()
            assertEquals(host, f.state.selected.value)
            assertEquals("1", f.state.panes.value.displayed?.id)
            assertEquals(setOf("1"), f.acquired.keys)
        }
    }

    @Test
    fun successfulDiscoveryRejectsQueuedRemovedOrReplacedHost() {
        for (currentHosts in listOf(
            emptyList(),
            listOf(host.copy(tunnelId = "replacement-tunnel")),
            listOf(host.copy(localAccountId = "local-account-b")),
            listOf(host.copy(serviceId = "replacement-service")),
        )) {
            Fixture().use { f ->
                assertEquals(listOf(host), f.state.hosts.value)
                assertTrue(f.state.canConnect)
                val queuedConnect = { f.state.connect(host) }
                f.state.beginDiscovery()
                f.state.completeDiscovery(Result.success(currentHosts))
                assertEquals(currentHosts, f.state.hosts.value)
                assertTrue(f.state.canConnect)
                assertFalse(queuedConnect())
                assertNull(f.state.selected.value)
                assertNull(f.state.panes.value.displayed)
                assertTrue(f.acquired.isEmpty())
                assertTrue(f.callbacks.isEmpty())
                currentHosts.singleOrNull()?.let { current ->
                    // A value-equivalent current row remains usable without object-identity coupling.
                    assertTrue(f.state.connect(current.copy()))
                    f.deliver()
                    assertEquals(current, f.state.selected.value)
                    assertEquals(current.localAccountId, f.acquired.getValue("1").accountId)
                }
            }
        }
    }

    @Test
    fun discoveryResetForgetsHostsAndRejectsPriorConnectUntilCurrentDiscoverySucceeds() {
        Fixture().use { f ->
            f.state.completeDiscovery(Result.success(listOf(host)))
            assertTrue(f.state.canConnect)
            val queuedConnect = { f.state.connect(host) }
            f.state.closeTerminal()
            f.state.resetDiscovery()
            assertTrue(f.state.hosts.value.isEmpty())
            assertFalse(f.state.canConnect)
            f.state.clearFeedback()
            assertFalse(queuedConnect())
            assertTrue(f.acquired.isEmpty())
            assertTrue(f.callbacks.isEmpty())

            val current = host.copy(localAccountId = "local-account-b")
            f.state.beginDiscovery()
            assertFalse(f.state.canConnect)
            f.state.completeDiscovery(Result.success(listOf(current)))
            assertEquals(listOf(current), f.state.hosts.value)
            assertTrue(f.state.canConnect)
            assertFalse(queuedConnect())
            assertTrue(f.state.connect(current))
            f.deliver()
            assertEquals("local-account-b", f.acquired.getValue("1").accountId)
        }
    }

    @Test
    fun delayedReleaseFailureCannotReplaceANewHostAndCurrentCloseStillReports() {
        for (deliverAfterNewPane in listOf(false, true)) {
            Fixture(failRelease = true).use { f ->
                assertTrue(f.state.connect(host)); f.deliver()
                f.state.closeTerminal()
                val oldFailure = f.callbacks.poll(2, TimeUnit.SECONDS) ?: error("Missing release failure")
                assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
                assertEquals("local-account-a", f.acquired.getValue("1").accountId)
                val other = host.copy(serviceId = "other", name = "Other shell", deviceId = "other-device", localAccountId = "local-account-b")
                f.state.beginDiscovery()
                f.state.completeDiscovery(Result.success(listOf(other)))
                assertTrue(f.state.connect(other))
                if (!deliverAfterNewPane) oldFailure()
                assertNull(f.state.error.value)
                f.deliver()
                val current = f.panes.getValue("2")
                current.callbacks.established()
                current.callbacks.firstOutput()
                if (deliverAfterNewPane) oldFailure()
                assertEquals(other, f.state.selected.value)
                assertEquals("2", f.state.panes.value.displayed?.id)
                assertFalse(f.state.panes.value.displayedClosed)
                assertFalse(f.state.loading.value)
                assertNull(f.state.error.value)
                assertEquals(0, current.closes)

                // The same failure is still actionable when this is the most recent connection.
                f.state.closeTerminal()
                f.deliver()
                assertSame(f.acquired.getValue("2"), f.releases.poll(2, TimeUnit.SECONDS))
                assertEquals("local-account-b", f.acquired.getValue("2").accountId)
                assertNull(f.state.selected.value)
                assertNull(f.state.panes.value.displayed)
                assertEquals(
                    "Remote cleanup could not be confirmed. Check the remote host before connecting again. " +
                        "Reconnect starts a new session and does not retry cleanup. Details: release 2 failed",
                    f.state.error.value,
                )
                assertEquals(1, current.closes)
            }
        }
    }

    @Test
    fun pendingAcquisitionAndRemoteClosureUpdateRetainedStateWithoutScreenCallbacks() {
        Fixture(failRelease = true).use { f ->
            assertTrue(f.state.connect(host))
            assertEquals(host, f.state.selected.value)
            assertTrue(f.state.loading.value)
            // No Activity/observer is attached when the pending completion is delivered.
            f.deliver()
            val pane = f.state.resource("1")
            f.panes.getValue("1").callbacks.ended("remote EOF")
            assertSame(pane, f.state.resource("1"))
            assertTrue(f.state.panes.value.visibleClosed)
            assertEquals("remote EOF", f.state.error.value)
            assertEquals(host, f.state.selected.value)
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            assertEquals(0, f.panes.getValue("1").closes)
            f.deliver()
            val cleanupNotice = "Remote cleanup could not be confirmed. Check the remote host before connecting again. " +
                "Reconnect starts a new session and does not retry cleanup. Details: release 1 failed"
            assertEquals(cleanupNotice, f.state.error.value)
            assertFalse(f.state.loading.value)
            assertTrue(f.state.panes.value.displayedClosed)
            assertSame(pane, f.state.resource("1"))
            // A second end does not retry cleanup or discard the retained transcript.
            f.panes.getValue("1").callbacks.ended("late EOF")
            assertEquals(cleanupNotice, f.state.error.value)
            assertTrue(f.state.reconnect("1")); f.deliver()
            assertEquals(setOf("1", "2"), f.acquired.keys)
            assertEquals("2", f.state.panes.value.candidate?.id)
            assertEquals(host, f.state.selected.value)
            // The serialized open completed after old cleanup: no second release was issued.
            assertTrue(f.releases.isEmpty())
            val fresh = f.panes.getValue("2")
            fresh.callbacks.established()
            fresh.callbacks.firstOutput()
            assertEquals("2", f.state.panes.value.displayed?.id)
            assertEquals(1, f.panes.getValue("1").closes)
            assertEquals(0, fresh.closes)
            assertNull(f.state.error.value)
        }
    }

    @Test
    fun failedReconnectKeepsTheExactPreviousTranscriptResource() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            assertTrue(f.state.reconnect("1")); f.deliver()
            val candidate = f.panes.getValue("2")
            candidate.callbacks.established()
            assertEquals("2", f.state.panes.value.displayed?.id)
            candidate.callbacks.ended("closed before output")
            assertEquals("1", f.state.panes.value.displayed?.id)
            assertSame(old, f.state.resource("1"))
            assertEquals(0, old.closes)
            assertEquals(1, candidate.closes)
            assertEquals(host, f.state.selected.value)
        }
    }

    @Test
    fun failedDisplayedReconnectRetainsEveryUnsentDraftWithoutReplayingIt() {
        val previewText = "a".repeat(255) + "😀" + " trailing text"
        val preview = terminalDraftPreview(previewText)
        assertEquals("a".repeat(255) + "😀", preview.text)
        assertTrue(preview.truncated)
        assertEquals(previewText.encodeToByteArray().size, preview.bytes)
        assertEquals(TerminalDraftPreview("short", false, 5), terminalDraftPreview("short"))
        assertEquals(TerminalDraftPreview("", false, 0), terminalDraftPreview(""))
        assertEquals("😀".repeat(256), terminalDraftPreview("😀".repeat(257)).text)

        for (rendererFailure in listOf(false, true)) {
            Fixture().use { f ->
                fun fail(pane: Pane, failure: String? = "closed before output") {
                    if (rendererFailure) pane.callbacks.failed(
                        TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
                    else pane.callbacks.ended(failure)
                }
                fun readyCandidate(id: String): Pane {
                    assertTrue(f.state.reconnect("1")); f.deliver()
                    return f.panes.getValue(id).also {
                        it.callbacks.established()
                        it.commandInput.updateAvailability(true)
                        assertEquals("", it.commandInput.draft.text)
                        assertTrue(it.sent.isEmpty())
                        // Local readiness clears loading, but an editable candidate still owns this attempt.
                        assertFalse(f.state.reconnect("1"))
                        assertEquals(id, f.state.panes.value.candidate?.id)
                    }
                }
                assertTrue(f.state.connect(host)); f.deliver()
                val old = f.panes.getValue("1")
                old.commandInput.updateAvailability(true)
                assertTrue(old.commandInput.edit(TextFieldValue("old transcript draft")))
                old.callbacks.ended(null)

                val first = readyCandidate("2")
                val firstDraft = "printf 'first unsent'\nsecond line"
                assertTrue(first.commandInput.edit(TextFieldValue(firstDraft)))
                fail(first)
                val specificFailure = f.state.error.value
                assertEquals(if (rendererFailure)
                    TerminalViewFailure(TerminalViewFailureReason.RENDERER, true).message
                    else "closed before output", specificFailure)
                val recovered = checkNotNull(f.state.failedReconnectDraft.value)
                assertEquals("2", recovered.candidateId)
                assertEquals(firstDraft, recovered.text)
                assertSame(old, f.state.resource("1"))
                assertEquals("1", f.state.panes.value.displayed?.id)
                assertTrue(f.state.panes.value.displayedClosed)
                assertEquals("old transcript draft", old.commandInput.draft.text)
                assertEquals(0, old.closes)
                assertEquals(1, first.closes)
                assertTrue(first.sent.isEmpty())
                fail(first)
                first.callbacks.firstOutput()
                assertSame(recovered, f.state.failedReconnectDraft.value)

                // Reading/copying text never resolves it, and refused retries allocate no forward or pane.
                val copyableText = recovered.text
                repeat(3) { assertFalse(f.state.reconnect("1")) }
                assertEquals(firstDraft, copyableText)
                assertSame(recovered, f.state.failedReconnectDraft.value)
                assertEquals(setOf("1", "2"), f.acquired.keys)
                assertEquals(setOf("1", "2"), f.panes.keys)
                assertFalse(f.state.loading.value)
                assertFalse(f.state.discardRecoveredDraft("wrong session", recovered))
                assertFalse(f.state.discardRecoveredDraft("1", RecoveredTerminalDraft("2", firstDraft)))
                assertTrue(f.state.isCurrentRecoveredDraft("1", recovered))
                assertTrue(f.state.discardRecoveredDraft("1", recovered))
                assertEquals(specificFailure, f.state.error.value)
                assertFalse(f.state.discardRecoveredDraft("1", recovered))
                assertEquals("old transcript draft", old.commandInput.draft.text)

                val empty = readyCandidate("3")
                fail(empty)
                assertNull(f.state.failedReconnectDraft.value)
                val second = readyCandidate("4")
                // Equal text must not let an old UI callback discard a newly owned recovery record.
                assertTrue(second.commandInput.edit(TextFieldValue(firstDraft)))
                fail(second, null)
                val remainingFailure = f.state.error.value
                assertEquals(if (rendererFailure)
                    TerminalViewFailure(TerminalViewFailureReason.RENDERER, true).message
                    else "The connection closed before remote output arrived.", remainingFailure)
                val newer = checkNotNull(f.state.failedReconnectDraft.value)
                assertEquals(firstDraft, newer.text)
                assertNotSame(recovered, newer)
                assertFalse(f.state.isCurrentRecoveredDraft("1", recovered))
                assertFalse(f.state.discardRecoveredDraft("1", recovered))
                assertSame(newer, f.state.failedReconnectDraft.value)
                assertTrue(second.sent.isEmpty())
                assertTrue(f.state.discardRecoveredDraft("1", newer))
                assertEquals(remainingFailure, f.state.error.value)

                // Explicit resolution permits a fresh empty editor; no draft is restored or sent.
                val fresh = readyCandidate("5")
                fail(first)
                first.callbacks.firstOutput()
                assertEquals("5", f.state.panes.value.displayed?.id)
                assertNull(f.state.failedReconnectDraft.value)
                assertEquals("", fresh.commandInput.draft.text)
                assertTrue(fresh.sent.isEmpty())
                assertTrue(old.sent.isEmpty())
                assertTrue(fresh.commandInput.edit(TextFieldValue("new explicit command")))
                assertTrue(fresh.commandInput.send())
                assertEquals(listOf("new explicit command\n"), fresh.sent)
                fresh.callbacks.firstOutput()
                assertEquals(1, old.closes)
                assertEquals("5", f.state.panes.value.visible?.id)
                assertFalse(f.state.discardRecoveredDraft("1", newer))

                fresh.callbacks.ended(null)
                assertTrue(f.state.reconnect("5")); f.deliver()
                val last = f.panes.getValue("6")
                last.callbacks.established()
                last.commandInput.updateAvailability(true)
                assertTrue(last.commandInput.edit(TextFieldValue("last unsent draft")))
                fail(last)
                val closing = checkNotNull(f.state.failedReconnectDraft.value)
                f.state.closeTerminal()
                assertNull(f.state.failedReconnectDraft.value)
                assertFalse(f.state.discardRecoveredDraft("5", closing))
                assertEquals(1, old.closes)
                assertEquals(1, fresh.closes)
                assertEquals(1, last.closes)
                assertTrue(last.sent.isEmpty())
            }
        }
    }

    @Test
    fun firstOutputPromotesTheSameCandidateAndClosesOnlyTheOldResource() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            assertTrue(f.state.reconnect("1")); f.deliver()
            val candidate = f.panes.getValue("2")
            candidate.callbacks.established()
            candidate.callbacks.firstOutput()
            candidate.callbacks.firstOutput()
            assertSame(candidate, f.state.resource("2"))
            assertEquals(1, old.closes)
            assertEquals(0, candidate.closes)
            f.state.closeTerminal()
            f.state.closeTerminal()
            assertEquals(1, candidate.closes)
            assertNull(f.state.selected.value)
            assertNull(f.state.panes.value.displayed)
        }
    }

    @Test
    fun finalOwnerClearRejectsAQueuedOpenAndReleasesItsForward() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host))
            val pending = f.callbacks.poll(2, TimeUnit.SECONDS) ?: error("Missing open result")
            f.state.close()
            pending()
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            assertTrue(f.panes.isEmpty())
            assertNull(f.state.selected.value)
            assertFalse(f.state.connect(host))
        }
    }

    @Test
    fun synchronousFirstStartupFailureRetainsTheClosedPaneAndRecoveryState() {
        Fixture().use { f ->
            f.failNextStart = true
            assertTrue(f.state.connect(host)); f.deliver()
            assertEquals("1", f.state.panes.value.displayed?.id)
            assertTrue(f.state.panes.value.displayedClosed)
            assertEquals(host, f.state.selected.value)
            assertFalse(f.state.loading.value)
            assertTrue(f.state.error.value.orEmpty().contains("could not be loaded"))
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
        }
    }

    @Test
    fun synchronousCandidateStartupFailureRollsBackToTheExactOldPane() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            f.failNextStart = true
            assertTrue(f.state.reconnect("1")); f.deliver()
            assertSame(old, f.state.resource("1"))
            assertEquals("1", f.state.panes.value.displayed?.id)
            assertTrue(f.state.panes.value.displayedClosed)
            assertFalse(f.state.loading.value)
            assertEquals(0, old.closes)
            assertEquals(1, f.panes.getValue("2").closes)
            assertTrue(f.state.error.value.orEmpty().contains("could not be loaded"))
        }
    }


    @Test
    fun activeRendererLossRetainsRecoveryIdentityAndAllowsReconnect() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertTrue(f.state.panes.value.displayedClosed)
            assertEquals(host, f.state.selected.value)
            assertTrue(f.state.error.value.orEmpty().contains("display stopped"))
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            assertTrue(f.state.reconnect("1")); f.deliver()
            assertEquals("2", f.state.panes.value.candidate?.id)
        }
    }

    @Test
    fun endedHistoryRendererLossUpdatesNativeErrorWithoutASecondRelease() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            old.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertTrue(f.state.error.value.orEmpty().contains("display stopped"))
            assertTrue(f.state.panes.value.displayedClosed)
            assertSame(old, f.state.resource("1"))
            assertTrue(f.releases.isEmpty())
        }
    }

    @Test
    fun hiddenHistoryRendererLossDoesNotInterruptTheVisibleCandidate() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            assertTrue(f.state.reconnect("1")); f.deliver()
            val candidate = f.panes.getValue("2")
            candidate.callbacks.established()
            old.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertEquals("2", f.state.panes.value.displayed?.id)
            assertFalse(f.state.panes.value.displayedClosed)
            assertNull(f.state.error.value)
            assertTrue(f.releases.isEmpty())
            candidate.callbacks.firstOutput()
            assertSame(candidate, f.state.resource("2"))
            assertEquals(1, old.closes)
        }
    }

    @Test
    fun candidateRendererLossRollsBackAndLateFailureCannotDamageNewSession() {
        Fixture().use { f ->
            assertTrue(f.state.connect(host)); f.deliver()
            val old = f.panes.getValue("1")
            old.callbacks.ended(null)
            assertSame(f.acquired.getValue("1"), f.releases.poll(2, TimeUnit.SECONDS))
            assertTrue(f.state.reconnect("1")); f.deliver()
            val candidate = f.panes.getValue("2")
            candidate.callbacks.established()
            candidate.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertSame(old, f.state.resource("1"))
            assertTrue(f.state.panes.value.displayedClosed)
            assertEquals(1, candidate.closes)
            assertSame(f.acquired.getValue("2"), f.releases.poll(2, TimeUnit.SECONDS))
            assertTrue(f.state.reconnect("1")); f.deliver()
            val fresh = f.panes.getValue("3")
            fresh.callbacks.established()
            candidate.callbacks.failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, true))
            assertEquals("3", f.state.panes.value.displayed?.id)
            assertNull(f.state.error.value)
            assertEquals(0, fresh.closes)
        }
    }
}
