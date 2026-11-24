package com.smallthingz.centeralssh

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalInteractiveInputTest {
    private data class Delivery(
        val lease: TerminalInputLease,
        val id: Long,
        val action: TerminalInputAction,
    )

    private class Harness(maxActions: Int = 64, maxBytes: Int = 1024 * 1024) {
        val sent = mutableListOf<Delivery>()
        var dispatch: (Delivery) -> Boolean = { true }
        val queue = TerminalInputQueue(
            dispatch = { lease, id, action ->
                Delivery(lease, id, action).let { delivery ->
                    sent += delivery
                    dispatch(delivery)
                }
            },
            maxActions = maxActions,
            maxBytes = maxBytes,
        )
        val host = Any()
        val lease = requireNotNull(queue.updateHost(host, true))
        val input = TerminalInteractiveInput(queue).also { it.bindLease(lease) }

        fun ack(
            delivery: Delivery = sent.last(),
            result: TerminalInputResult = TerminalInputResult.Accepted,
        ) = queue.acknowledge(delivery.lease, delivery.id, result)
    }

    @Test
    fun actionsRemainOrderedUntilTheirExactLeaseAndIdAreAcknowledged() {
        val h = Harness()
        val first = TerminalInputAction.Commit("one")
        val second = TerminalInputAction.Commit("two")
        assertTrue(h.queue.offer(h.lease, first))
        assertTrue(h.queue.offer(h.lease, second))
        assertEquals(2, h.queue.state.pending)
        assertEquals(1, h.sent.size)

        val firstDelivery = h.sent.single()
        // Equal token text is not ownership of the native lease.
        h.queue.acknowledge(
            TerminalInputLease(h.lease.token),
            firstDelivery.id,
            TerminalInputResult.Accepted,
        )
        h.queue.acknowledge(h.lease, firstDelivery.id + 1, TerminalInputResult.Accepted)
        assertEquals(2, h.queue.state.pending)
        assertEquals(1, h.sent.size)

        h.ack(firstDelivery)
        assertEquals(1, h.queue.state.pending)
        assertEquals(2, h.sent.size)
        assertSame(second, h.sent.last().action)
        h.ack()
        assertEquals(0, h.queue.state.pending)
        assertTrue(h.queue.state.canAccept)
    }

    @Test
    fun failedPostRetainsExactPayloadAndRetriesOnlyByExplicitAction() {
        val h = Harness()
        h.dispatch = { false }
        val action = TerminalInputAction.Commit("retained \uD83D\uDE00")
        // True means bounded queue ownership, even though the page rejects dispatch.
        assertTrue(h.queue.offer(h.lease, action))
        assertEquals(1, h.queue.state.pending)
        assertTrue(h.queue.state.canRetry)
        assertFalse(h.queue.state.canAccept)
        assertNotNull(h.queue.state.error)
        assertFalse(h.queue.offer(h.lease, TerminalInputAction.Commit("must wait")))
        assertEquals(1, h.sent.size)

        h.dispatch = { true }
        assertTrue(h.queue.retryRejected())
        assertEquals(2, h.sent.size)
        assertTrue(h.sent.last().id > h.sent.first().id)
        assertSame(action, h.sent.last().action)
        h.ack()
        assertEquals(0, h.queue.state.pending)
        assertNull(h.queue.state.error)
    }

    @Test
    fun dispatchExceptionAfterPostingIsUncertainAndNeverRetried() {
        val h = Harness()
        h.dispatch = { throw IllegalStateException("post result unavailable") }
        assertTrue(h.input.commit(h.lease, "draft"))
        assertEquals(1, h.sent.size)
        assertEquals(1, h.queue.state.pending)
        assertFalse(h.queue.state.canRetry)
        assertFalse(h.queue.retryRejected())
        assertFalse(h.input.commit(h.lease, "later"))
        h.dispatch = { true }
        // A late, exact acceptance settles the attempt without sending it twice.
        h.ack()
        assertEquals(0, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        assertTrue(h.input.commit(h.lease, "confirmed next"))
        assertEquals(2, h.sent.size)
    }

    @Test
    fun asynchronousRejectionBlocksLaterActionsUntilExplicitRetryIsAccepted() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "first"))
        assertTrue(h.input.commit(h.lease, "second"))
        val first = h.sent.single()
        h.ack(first, TerminalInputResult.Rejected)
        assertEquals(1, h.sent.size)
        assertEquals(2, h.queue.state.pending)
        assertTrue(h.queue.state.canRetry)
        assertFalse(h.input.commit(h.lease, "third"))

        assertTrue(h.queue.retryRejected())
        assertEquals(2, h.sent.size)
        assertTrue(h.sent.last().id > first.id)
        h.ack()
        assertEquals(3, h.sent.size)
        assertEquals(TerminalInputAction.Commit("second"), h.sent.last().action)
        h.ack()
        assertEquals(0, h.queue.state.pending)
    }

    @Test
    fun uncertainSynchronousAcknowledgementCannotBeDowngradedByDispatchFailure() {
        for (throwsAfterAck in listOf(false, true)) {
            val h = Harness()
            h.dispatch = { delivery ->
                h.ack(delivery, TerminalInputResult.Unknown)
                if (throwsAfterAck) throw IllegalStateException("lost post result")
                false
            }
            assertTrue(h.input.commit(h.lease, "possibly delivered"))
            assertEquals(1, h.queue.state.pending)
            assertFalse(h.queue.state.canRetry)
            assertFalse(h.queue.retryRejected())
            assertEquals(1, h.sent.size)
            h.ack(result = TerminalInputResult.Rejected)
            assertFalse(h.queue.state.canRetry)
            assertFalse(h.queue.retryRejected())
            h.ack()
            assertEquals(0, h.queue.state.pending)
            assertEquals(1, h.sent.size)
        }
    }

    @Test
    fun retryUsesANewAttemptIdentityAndIgnoresEveryLateOldAcknowledgement() {
        val h = Harness()
        val payload = TerminalInputAction.Commit("retry me once")
        assertTrue(h.queue.offer(h.lease, payload))
        val rejected = h.sent.single()
        h.ack(rejected, TerminalInputResult.Rejected)
        assertTrue(h.queue.retryRejected())
        val retry = h.sent.last()
        assertTrue(retry.id > rejected.id)
        assertSame(payload, retry.action)
        for (staleResult in TerminalInputResult.entries) {
            h.ack(rejected, staleResult)
            assertEquals(1, h.queue.state.pending)
            assertFalse(h.queue.state.canRetry)
            assertFalse(h.queue.retryRejected())
            assertEquals(2, h.sent.size)
        }
        h.ack(retry)
        assertEquals(0, h.queue.state.pending)
        assertEquals(2, h.sent.size)
    }

    @Test
    fun originalDispatchOutcomeCannotSettleAReentrantRetryAttempt() {
        for (throwsAfterRetry in listOf(false, true)) {
            val h = Harness()
            h.dispatch = { delivery ->
                if (h.sent.size == 1) {
                    h.ack(delivery, TerminalInputResult.Rejected)
                    assertTrue(h.queue.retryRejected())
                    if (throwsAfterRetry) throw IllegalStateException("old attempt result lost")
                    false
                } else true
            }
            assertTrue(h.input.commit(h.lease, "explicit retry"))
            assertEquals(2, h.sent.size)
            assertTrue(h.sent.last().id > h.sent.first().id)
            assertEquals(1, h.queue.state.pending)
            assertFalse(h.queue.state.canRetry)
            assertFalse(h.queue.retryRejected())
            assertEquals(TerminalPendingStatus.Dispatched, h.queue.pendingInput().single().status)
            h.ack()
            assertEquals(0, h.queue.state.pending)
            assertEquals(2, h.sent.size)
        }
    }

    @Test
    fun pendingReviewSnapshotRetainsExactPayloadWithoutGrantingRetiredRetry() {
        val h = Harness()
        val first = TerminalInputAction.Paste("first\n\uD83D\uDE00")
        val second = TerminalInputAction.Commit("second\r\u20AC")
        assertTrue(h.queue.offer(h.lease, first))
        assertTrue(h.queue.offer(h.lease, second))
        val original = h.queue.pendingInput()
        assertEquals(2, original.size)
        assertSame(first, original[0].action)
        assertSame(second, original[1].action)
        assertEquals(TerminalPendingStatus.Dispatched, original[0].status)
        assertEquals(TerminalPendingStatus.Queued, original[1].status)

        h.ack(result = TerminalInputResult.Rejected)
        val rejected = h.queue.pendingInput()
        assertTrue(rejected[0].canRetry)
        assertEquals(TerminalPendingStatus.Rejected, rejected[0].status)
        // A retained review snapshot does not silently mutate beneath the reviewer.
        assertEquals(TerminalPendingStatus.Dispatched, original[0].status)
        assertFalse(original[0].canRetry)
        h.queue.updateHost(h.host, false)
        h.queue.updateHost(h.host, true)
        val retired = h.queue.pendingInput()
        assertEquals(listOf(first, second), retired.map { it.action })
        assertTrue(retired.none { it.canRetry })
        assertFalse(h.queue.retryRejected())
        assertEquals(1, h.sent.size)
    }

    @Test
    fun acceptedSynchronousAcknowledgementIsNotResurrectedByDispatchFailure() {
        for (throwsAfterAck in listOf(false, true)) {
            val h = Harness()
            h.dispatch = { delivery ->
                h.ack(delivery)
                if (throwsAfterAck) throw IllegalStateException("failure after acceptance")
                false
            }
            assertTrue(h.input.commit(h.lease, "delivered once"))
            assertEquals(0, h.queue.state.pending)
            assertFalse(h.queue.state.canRetry)
            assertFalse(h.queue.retryRejected())
            assertTrue(h.queue.state.canAccept)
            assertEquals(1, h.sent.size)
        }
    }

    @Test
    fun uncertainDeliveryCannotBeRetriedAndOnlyMatchingLateAcceptanceSettlesIt() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "possibly delivered"))
        val first = h.sent.single()
        h.ack(first, TerminalInputResult.Unknown)
        assertFalse(h.queue.state.canRetry)
        assertFalse(h.queue.retryRejected())
        assertFalse(h.input.commit(h.lease, "later"))
        assertEquals(1, h.sent.size)
        assertEquals(1, h.queue.state.pending)

        h.ack(first)
        assertEquals(0, h.queue.state.pending)
        assertTrue(h.queue.state.canAccept)
        assertTrue(h.input.commit(h.lease, "confirmed next"))
        assertEquals(2, h.sent.size)
    }

    @Test
    fun pauseAndResumeNeverReplayOldQueuedInputIntoANewLease() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "in flight"))
        assertTrue(h.input.commit(h.lease, "not dispatched"))
        val inFlight = h.sent.single()
        assertNull(h.queue.updateHost(h.host, false))
        val resumed = requireNotNull(h.queue.updateHost(h.host, true))
        assertNotSame(h.lease, resumed)
        assertFalse(h.queue.state.canAccept)
        assertFalse(h.queue.retryRejected())
        assertFalse(h.input.commit(h.lease, "stale producer"))
        assertEquals(1, h.sent.size)

        h.ack(inFlight)
        assertEquals(1, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        assertFalse(h.queue.retryRejected())
        assertFalse(h.queue.offer(resumed, TerminalInputAction.Commit("new producer")))
        h.queue.discardPending()
        val afterDiscard = requireNotNull(h.queue.state.lease)
        assertNotSame(resumed, afterDiscard)
        assertFalse(h.queue.offer(resumed, TerminalInputAction.Commit("revoked producer")))
        assertTrue(h.queue.offer(afterDiscard, TerminalInputAction.Commit("explicit fresh input")))
        assertEquals(2, h.sent.size)
        assertSame(afterDiscard, h.sent.last().lease)
    }

    @Test
    fun equalButDistinctHostIdentityDoesNotInheritAdmission() {
        val h = Harness()
        val firstHost = String(charArrayOf('h', 'o', 's', 't'))
        val secondHost = String(charArrayOf('h', 'o', 's', 't'))
        assertEquals(firstHost, secondHost)
        assertNotSame(firstHost, secondHost)
        val first = requireNotNull(h.queue.updateHost(firstHost, true))
        assertSame(first, h.queue.updateHost(firstHost, true))
        val second = requireNotNull(h.queue.updateHost(secondHost, true))
        assertNotSame(first, second)
        assertFalse(h.queue.offer(first, TerminalInputAction.Commit("old")))
        assertTrue(h.queue.offer(second, TerminalInputAction.Commit("new")))
        assertEquals(1, h.sent.size)
    }

    @Test
    fun leaseRotationInsideDispatchDoesNotGiveOldCallbacksNewAdmission() {
        val h = Harness()
        var replacement: TerminalInputLease? = null
        h.dispatch = {
            replacement = h.queue.updateHost(Any(), true)
            true
        }
        assertTrue(h.input.commit(h.lease, "old in flight"))
        val old = h.sent.single()
        assertNotSame(h.lease, replacement)
        assertFalse(h.queue.state.canAccept)
        assertFalse(h.queue.retryRejected())
        assertFalse(h.queue.offer(replacement, TerminalInputAction.Commit("too soon")))
        h.dispatch = { true }
        h.ack(old)
        assertEquals(0, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        assertFalse(h.queue.offer(h.lease, TerminalInputAction.Commit("stale producer")))
        assertTrue(h.queue.offer(replacement, TerminalInputAction.Commit("fresh producer")))
        assertSame(replacement, h.sent.last().lease)
        h.ack(old)
        assertEquals(1, h.queue.state.pending)
        assertEquals(2, h.sent.size)
    }

    @Test
    fun discardRevokesOutstandingCallbacksWithoutReusingActionIds() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "old"))
        val old = h.sent.single()
        h.queue.discardPending()
        val replacement = requireNotNull(h.queue.state.lease)
        assertNotSame(h.lease, replacement)
        assertFalse(h.queue.offer(h.lease, TerminalInputAction.Commit("stale")))
        assertTrue(h.queue.offer(replacement, TerminalInputAction.Commit("new")))
        val current = h.sent.last()
        assertTrue(current.id > old.id)
        h.ack(old)
        assertEquals(1, h.queue.state.pending)
        assertEquals(2, h.sent.size)
        h.ack(current)
        assertEquals(0, h.queue.state.pending)
    }

    @Test
    fun closedSessionNeverDispatchesQueuedWorkOrAcceptsNewHosts() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "in flight"))
        assertTrue(h.input.commit(h.lease, "queued"))
        val original = h.sent.single()
        h.queue.close()
        assertFalse(h.queue.state.canAccept)
        assertFalse(h.queue.state.canRetry)
        assertNull(h.queue.state.lease)
        assertNull(h.queue.updateHost(Any(), true))
        assertFalse(h.queue.offer(h.lease, TerminalInputAction.Commit("new")))
        assertFalse(h.queue.retryRejected())
        h.ack(original)
        assertEquals(1, h.queue.state.pending)
        assertEquals(1, h.sent.size)
    }

    @Test
    fun utf8ByteBudgetRefusesNewInputWithoutEvictingOwnedActions() {
        val h = Harness(maxBytes = 6)
        assertTrue(h.input.commit(h.lease, "\u20AC"))
        assertTrue(h.input.commit(h.lease, "\u20AC"))
        assertFalse(h.input.commit(h.lease, "x"))
        assertEquals(2, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        h.ack()
        assertTrue(h.input.commit(h.lease, "x"))
        assertEquals(2, h.queue.state.pending)
        h.ack()
        assertEquals(TerminalInputAction.Commit("x"), h.sent.last().action)
        h.ack()
        assertEquals(0, h.queue.state.pending)
    }

    @Test
    fun actionBudgetAndSingleFrameBudgetRejectWithoutTruncation() {
        val count = Harness(maxActions = 2)
        assertTrue(count.input.commit(count.lease, "a"))
        assertTrue(count.input.commit(count.lease, "b"))
        assertFalse(count.input.commit(count.lease, "c"))
        assertEquals(2, count.queue.state.pending)

        val frame = Harness()
        val exactBoundary = "\u00E9".repeat(32_752)
        assertFalse(frame.input.commit(frame.lease, exactBoundary + "\u00E9"))
        assertEquals(0, frame.queue.state.pending)
        assertEquals(0, frame.sent.size)
        assertTrue(frame.input.commit(frame.lease, exactBoundary))
        assertEquals(exactBoundary, (frame.sent.single().action as TerminalInputAction.Commit).text)
    }

    @Test
    fun emptyInputRequiresAdmissionButDoesNotConsumeQueueCapacity() {
        val h = Harness(maxActions = 1)
        assertFalse(h.queue.offer(null, TerminalInputAction.Commit("")))
        assertTrue(h.input.commit(h.lease, ""))
        assertEquals(0, h.queue.state.pending)
        assertEquals(0, h.sent.size)
        assertTrue(h.input.commit(h.lease, "x"))
        assertEquals(1, h.sent.size)
    }

    @Test
    fun ordinaryCommitAndExplicitPasteStayDifferentActions() {
        val h = Harness()
        assertTrue(h.input.commit(h.lease, "one\r\ntwo\nthree\rfour"))
        assertEquals(TerminalInputAction.Commit("one\rtwo\rthree\rfour"), h.sent.single().action)
        h.ack()
        val pasted = "one\r\ntwo\n\uD83D\uDE00"
        assertTrue(h.input.paste(h.lease, pasted))
        // The actual xterm paste path owns bracketed-paste wrapping and newline handling.
        assertEquals(TerminalInputAction.Paste(pasted), h.sent.last().action)
    }

    @Test
    fun accessoryModifiersApplyToOneAcceptedActionAndReleaseOnLeaseChange() {
        val h = Harness()
        h.input.toggleCtrl()
        h.input.toggleAlt()
        assertTrue(h.input.ctrl)
        assertTrue(h.input.alt)
        assertTrue(h.input.commit(h.lease, "x"))
        assertEquals(TerminalInputAction.Key("x", 88, ctrl = true, alt = true), h.sent.single().action)
        assertFalse(h.input.ctrl)
        assertFalse(h.input.alt)
        h.ack()
        h.input.toggleCtrl()
        h.input.toggleAlt()
        val next = requireNotNull(h.queue.updateHost(Any(), true))
        h.input.bindLease(next)
        assertFalse(h.input.ctrl)
        assertFalse(h.input.alt)
    }

    @Test
    fun rejectedModifiedCompositionRetainsModifiersAndDoesNotEmitPartialText() {
        val h = Harness()
        h.input.toggleCtrl()
        assertFalse(h.input.commit(h.lease, "\u00E9"))
        assertTrue(h.input.ctrl)
        assertNotNull(h.input.error)
        assertEquals(0, h.sent.size)
        assertEquals(0, h.queue.state.pending)
        h.input.toggleCtrl()
        assertTrue(h.input.commit(h.lease, "\u00E9"))
        assertEquals(TerminalInputAction.Commit("\u00E9"), h.sent.single().action)
    }

    @Test
    fun refusedAdmissionKeepsAccessoryModifiersUntilExplicitCancellation() {
        val h = Harness()
        h.input.toggleCtrl()
        h.input.toggleAlt()
        assertFalse(h.input.commit(TerminalInputLease(h.lease.token), "x"))
        assertTrue(h.input.ctrl)
        assertTrue(h.input.alt)
        assertNotNull(h.input.error)
        h.input.cancelComposition(hadText = true)
        assertFalse(h.input.ctrl)
        assertFalse(h.input.alt)
        assertNotNull(h.input.error)
        assertEquals(0, h.sent.size)
    }

    @Test
    fun hardwareModifiersMergeWithAccessoryLatchAndCtrlSpaceIsPreserved() {
        val h = Harness()
        h.input.toggleAlt()
        assertTrue(h.input.key(h.lease, TerminalInputAction.Key(" ", 32, ctrl = true, repeat = true)))
        assertEquals(
            TerminalInputAction.Key(" ", 32, ctrl = true, alt = true, repeat = true),
            h.sent.single().action,
        )
        assertFalse(h.input.alt)
    }

    @Test
    fun softModifierTextPreservesPhysicalKeyAndShiftForXterm() {
        val cases = listOf(
            Triple("A", 65, false),
            Triple("?", 191, false),
            Triple("!", 49, false),
            Triple("@", 50, true),
            Triple("_", 189, true),
        )
        for ((text, keyCode, ctrl) in cases) {
            val h = Harness()
            if (ctrl) h.input.toggleCtrl() else h.input.toggleAlt()
            assertTrue(h.input.commit(h.lease, text))
            assertEquals(
                TerminalInputAction.Key(text, keyCode, shift = true, ctrl = ctrl, alt = !ctrl),
                h.sent.single().action,
            )
        }
    }

    @Test
    fun deletionBatchAppliesAccessoryModifiersOnceAfterWholeBatchAdmission() {
        val h = Harness()
        h.input.toggleCtrl()
        h.input.toggleAlt()
        assertTrue(h.input.delete(h.lease, 2, 1))
        assertFalse(h.input.ctrl)
        assertFalse(h.input.alt)
        assertEquals(3, h.queue.state.pending)
        assertEquals(TerminalInputAction.Key("Backspace", 8, ctrl = true, alt = true), h.sent.single().action)
        h.ack()
        assertEquals(TerminalInputAction.Key("Backspace", 8), h.sent.last().action)
        h.ack()
        assertEquals(TerminalInputAction.Key("Delete", 46), h.sent.last().action)
        h.ack()
        assertEquals(0, h.queue.state.pending)
    }

    @Test
    fun zeroDeletionValidatesLeaseWithoutConsumingModifiersOrError() {
        val h = Harness()
        h.input.toggleCtrl()
        h.input.toggleAlt()
        h.input.report("keep this notice")
        assertTrue(h.input.delete(h.lease, 0, 0))
        assertFalse(h.input.delete(TerminalInputLease(h.lease.token), 0, 0))
        assertTrue(h.input.ctrl)
        assertTrue(h.input.alt)
        assertEquals("keep this notice", h.input.error)
        assertEquals(0, h.queue.state.pending)
        assertEquals(0, h.sent.size)
    }

    @Test
    fun rejectedDeletionBatchPreservesLatchAndDoesNotQueueAnyPrefix() {
        val h = Harness(maxActions = 2)
        assertTrue(h.input.commit(h.lease, "in flight"))
        h.input.toggleCtrl()
        assertFalse(h.input.delete(h.lease, 2, 0))
        assertTrue(h.input.ctrl)
        assertEquals(1, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        h.ack()
        assertTrue(h.input.delete(h.lease, 1, 0))
        assertEquals(TerminalInputAction.Key("Backspace", 8, ctrl = true), h.sent.last().action)
        assertFalse(h.input.ctrl)
    }

    @Test
    fun batchByteBudgetRejectsEveryActionBeforeDispatchingAnyPrefix() {
        val h = Harness(maxBytes = 300)
        assertTrue(h.input.commit(h.lease, "x".repeat(64)))
        assertFalse(
            h.queue.offerBatch(
                h.lease,
                listOf(TerminalInputAction.Key("Backspace", 8), TerminalInputAction.Key("Delete", 46)),
            ),
        )
        assertEquals(1, h.queue.state.pending)
        assertEquals(1, h.sent.size)
        h.ack()
        assertEquals(0, h.queue.state.pending)
        assertEquals(1, h.sent.size)
    }

    @Test
    fun retainedDraftPreservesExactFragmentsAndNeverReplaysAcrossLeaseChange() {
        val h = Harness()
        h.input.retainDraft("first \u20AC\n")
        h.input.retainDraft("second \uD83D\uDE00")
        assertEquals("first \u20AC\nsecond \uD83D\uDE00", h.input.retainedDraft)
        val next = requireNotNull(h.queue.updateHost(Any(), true))
        h.input.bindLease(next)
        assertFalse(h.input.commit(next, "new input"))
        assertFalse(h.input.paste(next, "clipboard"))
        assertFalse(h.input.delete(next, 1, 0))
        assertEquals(0, h.sent.size)
        assertEquals(0, h.queue.state.pending)
        assertEquals("first \u20AC\nsecond \uD83D\uDE00", h.input.retainedDraft)
        h.input.discardRetainedDraft()
        assertNull(h.input.retainedDraft)
        assertTrue(h.input.commit(next, "explicit new input"))
        assertEquals(listOf(TerminalInputAction.Commit("explicit new input")), h.sent.map { it.action })
    }
}
