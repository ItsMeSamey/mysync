package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test

class TerminalPaneStateTest {
    private val old = LocalForward("old", "127.0.0.1", 1234)
    private val replacement = LocalForward("replacement", "127.0.0.1", 2345)
    private val retry = LocalForward("retry", "127.0.0.1", 3456)

    @Test
    fun metadataAndFailedLocalEstablishmentPreserveDisplayedTranscript() {
        val closed = TerminalPaneState().initial(old).ended(old.id)
        val pending = closed.offer(replacement)
        assertSame(old, pending.displayed)
        assertSame(old, pending.visible)
        assertSame(replacement, pending.candidate)
        assertTrue(pending.displayedClosed)
        assertFalse(pending.candidateReady)

        val failed = pending.ended(replacement.id)
        assertSame(old, failed.displayed)
        assertNull(failed.candidate)
        assertTrue(failed.displayedClosed)
        assertSame(failed, failed.established(replacement.id))
        assertSame(failed, failed.outputReceived(replacement.id))
        assertSame(retry, failed.offer(retry).candidate)
    }

    @Test
    fun locallyReadySilentCandidateCanBeDisplayedWhileOldHistoryRemainsRecoverable() {
        val pending = TerminalPaneState().initial(old).ended(old.id).offer(replacement)
        val ready = pending.established(replacement.id)
        assertSame(replacement, ready.displayed)
        assertFalse(ready.displayedClosed)
        assertTrue(ready.candidateReady)
        assertSame(old, ready.visible)
        assertSame(replacement, ready.candidate)
        assertSame(ready, ready.established(replacement.id))
        assertSame(ready, ready.ended(old.id))
        assertSame(ready, ready.offer(retry))

        // Remote establishment can still fail after the loopback socket connected.
        val failed = ready.ended(replacement.id)
        assertSame(old, failed.displayed)
        assertTrue(failed.displayedClosed)
        assertFalse(failed.candidateReady)
        assertNull(failed.candidate)
        assertSame(failed, failed.outputReceived(replacement.id))
        val retrying = failed.offer(retry)
        assertSame(old, retrying.displayed)
        assertSame(retry, retrying.candidate)
    }

    @Test
    fun firstRemoteBytesCommitOnlyTheReadyCandidateAndOldCallbacksBecomeHarmless() {
        val pending = TerminalPaneState().initial(old).ended(old.id).offer(replacement)
        assertSame(pending, pending.established(old.id))
        assertSame(pending, pending.established("unrelated"))
        val ready = pending.established(replacement.id)
        assertSame(ready, ready.outputReceived(old.id))
        assertSame(ready, ready.outputReceived("unrelated"))
        val committed = ready.outputReceived(replacement.id)
        assertSame(replacement, committed.displayed)
        assertSame(replacement, committed.visible)
        assertNull(committed.candidate)
        assertFalse(committed.candidateReady)
        assertFalse(committed.displayedClosed)
        assertSame(committed, committed.ended(old.id))
        assertSame(committed, committed.established(replacement.id))
        assertSame(committed, committed.outputReceived(replacement.id))
        assertSame(committed, committed.offer(retry))

        val closed = committed.ended(replacement.id)
        assertSame(replacement, closed.displayed)
        assertTrue(closed.displayedClosed)
        assertSame(closed, closed.ended(replacement.id))
    }

    @Test
    fun actualBytesAreRetainedWhenSocketClosureSuppressesQueuedReadiness() {
        val pending = TerminalPaneState().initial(old).ended(old.id).offer(replacement)
        // The socket can close after receiving bytes but before main delivers local readiness.
        val committed = pending.outputReceived(replacement.id)
        assertSame(replacement, committed.displayed)
        assertNull(committed.candidate)
        val ended = committed.ended(replacement.id)
        assertSame(replacement, ended.displayed)
        assertTrue(ended.displayedClosed)
        assertSame(ended, ended.established(replacement.id))
    }

    @Test
    fun closeInvalidatesBothPanesBeforeAndAfterLocalReadiness() {
        val pending = TerminalPaneState().initial(old).ended(old.id).offer(replacement)
        for (state in listOf(pending, pending.established(replacement.id))) {
            val cleared = state.clear()
            assertNull(cleared.visible)
            assertNull(cleared.candidate)
            assertNull(cleared.displayed)
            assertFalse(cleared.candidateReady)
            assertSame(cleared, cleared.established(replacement.id))
            assertSame(cleared, cleared.outputReceived(replacement.id))
            assertSame(cleared, cleared.ended(replacement.id))
            val fresh = cleared.initial(retry)
            assertSame(retry, fresh.displayed)
            assertSame(fresh, fresh.established(replacement.id))
            assertSame(fresh, fresh.outputReceived(replacement.id))
            assertSame(fresh, fresh.ended(old.id))
        }
    }

    @Test
    fun replacementRequiresAClosedTranscriptAndAFreshIdentity() {
        val empty = TerminalPaneState()
        assertSame(empty, empty.offer(replacement))
        val active = empty.initial(old)
        assertSame(active, active.offer(replacement))
        val closed = active.ended(old.id)
        assertSame(closed, closed.offer(old))
        assertSame(closed, closed.initial(replacement))
        val pending = closed.offer(replacement)
        assertSame(pending, pending.offer(retry))
        assertEquals(listOf(old.id, replacement.id), listOfNotNull(pending.visible, pending.candidate).map { it.id })
    }
}
