package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test

class TerminalInputDeliveryTest {
    private data class Call(val script: String, val completed: (Boolean?) -> Unit)
    private class Timer(val run: () -> Unit) {
        var canceled = false
        var onCancel: () -> Unit = {}
        fun cancel() { canceled = true; onCancel() }
    }
    private class Fixture {
        val host = Any()
        val calls = mutableListOf<Call>()
        val timers = mutableListOf<Timer>()
        val sent = mutableListOf<ByteArray>()
        var allowed = true
        var admission: () -> Boolean = { allowed }
        var sendResult = true
        var sendThrows = false
        var timerThrows = false
        var timerImmediate = false
        var encodeThrows = false
        var onInput: ((Call) -> Boolean)? = null
        val delivery = TerminalInputDelivery(
            evaluate = { script, completed ->
                val call = Call(script, completed)
                calls += call
                if (script.startsWith("window.centeralSetInputLease(")) {
                    completed(true)
                    true
                } else onInput?.invoke(call) ?: true
            },
            scheduleTimeout = { run ->
                if (timerThrows) error("scheduler unavailable")
                val timer = Timer(run)
                timers += timer
                if (timerImmediate) run()
                val cancel: () -> Unit = { timer.cancel() }
                cancel
            },
            allowed = { admission() },
            send = { bytes ->
                if (sendThrows) error("ownership uncertain")
                if (sendResult) sent += bytes
                sendResult
            },
            encodeAction = {
                if (encodeThrows) error("encoding failed")
                """{"type":"commit","text":"x"}"""
            },
        )
        fun start(): TerminalInputLease {
            delivery.updateHost(host, true)
            delivery.pageReady()
            return checkNotNull(delivery.queue.state.lease)
        }
        fun offer(): Long {
            assertTrue(delivery.queue.offer(delivery.queue.state.lease, TerminalInputAction.Commit("x")))
            return delivery.queue.pendingInput().last().id
        }
        fun inputCalls() = calls.filter { it.script.startsWith("window.centeralInput(") }
        fun commit(id: Long = delivery.queue.pendingInput().first().id, bytes: ByteArray = byteArrayOf(120)) =
            delivery.commit(checkNotNull(delivery.queue.state.lease).token, id, bytes)
        fun assertPending(status: TerminalPendingStatus) {
            assertEquals(1, delivery.queue.state.pending)
            assertEquals(status, delivery.queue.pendingInput().single().status)
        }
    }

    @Test fun pageReadinessAndHostAdmissionAreRequired() {
        val f = Fixture()
        assertNull(f.delivery.updateHost(f.host, true))
        assertFalse(f.delivery.queue.offer(null, TerminalInputAction.Commit("x")))
        assertTrue(f.inputCalls().isEmpty())
        f.delivery.pageReady()
        assertNotNull(f.delivery.queue.state.lease)
        f.allowed = false
        f.offer()
        f.assertPending(TerminalPendingStatus.Rejected)
        assertTrue(f.inputCalls().isEmpty())
    }

    @Test fun nativeCommitTransfersWholeBatchOnceAndCancelsTimer() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        val bytes = byteArrayOf(0, 127, -1)
        assertTrue(f.delivery.commit(lease.token, id, bytes))
        bytes[0] = 100
        assertArrayEquals(byteArrayOf(0, 127, -1), f.sent.single())
        assertEquals(0, f.delivery.queue.state.pending)
        assertTrue(f.timers.single().canceled)
        assertFalse(f.delivery.commit(lease.token, id, byteArrayOf(8)))
        assertEquals(1, f.sent.size)
        assertTrue(f.inputCalls().single().script.contains(",\"$id\","))
    }

    @Test fun evaluationSuccessAloneDoesNotAcknowledgeInput() {
        val f = Fixture()
        f.start()
        f.offer()
        f.inputCalls().single().completed(true)
        f.assertPending(TerminalPendingStatus.Dispatched)
        assertTrue(f.sent.isEmpty())
        f.timers.single().run()
        f.assertPending(TerminalPendingStatus.Unknown)
        assertFalse(f.delivery.queue.state.canRetry)
    }

    @Test fun lateCommitAfterTimeoutNeverSends() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        f.timers.single().run()
        assertFalse(f.delivery.commit(lease.token, id, byteArrayOf(1)))
        f.assertPending(TerminalPendingStatus.Unknown)
        assertTrue(f.sent.isEmpty())
    }

    @Test fun wrongIdentityCannotSettleCurrentAction() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        assertFalse(f.delivery.commit("different", id, byteArrayOf(1)))
        assertFalse(f.delivery.commit(lease.token, id + 1, byteArrayOf(1)))
        f.assertPending(TerminalPendingStatus.Dispatched)
        assertTrue(f.commit())
    }

    @Test fun oldEvaluationCannotRejectNextQueuedAction() {
        val f = Fixture()
        val lease = f.start()
        val first = f.offer()
        val oldEvaluation = f.inputCalls().single()
        val second = f.offer()
        assertEquals(1, f.inputCalls().size)
        assertTrue(f.delivery.commit(lease.token, first, byteArrayOf(1)))
        assertEquals(2, f.inputCalls().size)
        oldEvaluation.completed(false)
        f.assertPending(TerminalPendingStatus.Dispatched)
        assertTrue(f.delivery.commit(lease.token, second, byteArrayOf(2)))
        assertEquals(2, f.sent.size)
    }

    @Test fun sameHostRefreshPreservesPendingAttempt() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        assertSame(lease, f.delivery.updateHost(f.host, true))
        assertFalse(f.timers.single().canceled)
        assertTrue(f.delivery.commit(lease.token, id, byteArrayOf(1)))
    }

    @Test fun pauseRetiresPendingButReturnKeepsThePageReady() {
        val f = Fixture()
        val oldLease = f.start()
        val id = f.offer()
        assertNull(f.delivery.updateHost(f.host, false))
        f.assertPending(TerminalPendingStatus.Unknown)
        assertFalse(f.delivery.commit(oldLease.token, id, byteArrayOf(1)))
        val next = f.delivery.updateHost(f.host, true)
        assertNotNull(next)
        assertNotSame(oldLease, next)
        assertFalse(f.delivery.queue.state.canAccept)
        assertTrue(f.sent.isEmpty())
    }

    @Test fun hostChangeAndOldLeaseAnnouncementCannotDisableNewHost() {
        val f = Fixture()
        val old = f.start()
        val oldAnnouncement = f.calls.single()
        val next = f.delivery.updateHost(Any(), true)
        assertNotSame(old, next)
        oldAnnouncement.completed(false)
        assertSame(next, f.delivery.queue.state.lease)
        val id = f.offer()
        assertTrue(f.commit(id))
    }

    @Test fun invalidationRequiresANewPageReadyAndRejectsLateCallbacks() {
        val f = Fixture()
        val old = f.start()
        val id = f.offer()
        f.delivery.invalidate()
        assertNull(f.delivery.updateHost(f.host, true))
        assertFalse(f.delivery.commit(old.token, id, byteArrayOf(1)))
        f.delivery.pageReady()
        assertNotNull(f.delivery.queue.state.lease)
        f.assertPending(TerminalPendingStatus.Unknown)
        assertTrue(f.sent.isEmpty())
    }

    @Test fun discardRevokesOldCallbackAndAllowsExplicitNewInput() {
        val f = Fixture()
        val old = f.start()
        val id = f.offer()
        f.delivery.discardPending()
        val next = checkNotNull(f.delivery.queue.state.lease)
        assertNotSame(old, next)
        assertEquals(0, f.delivery.queue.state.pending)
        assertFalse(f.delivery.commit(old.token, id, byteArrayOf(1)))
        val nextId = f.offer()
        assertTrue(f.delivery.commit(next.token, nextId, byteArrayOf(2)))
        assertArrayEquals(byteArrayOf(2), f.sent.single())
    }

    @Test fun closeRetainsReviewablePendingWithoutRevival() {
        val f = Fixture()
        val old = f.start()
        val id = f.offer()
        f.delivery.close()
        f.delivery.pageReady()
        assertNull(f.delivery.updateHost(Any(), true))
        f.assertPending(TerminalPendingStatus.Unknown)
        assertFalse(f.delivery.commit(old.token, id, byteArrayOf(1)))
        assertTrue(f.timers.single().canceled)
        assertTrue(f.sent.isEmpty())
    }

    @Test fun falseAndUnknownEvaluationHaveDifferentRetryMeaning() {
        for (evaluation in listOf<Boolean?>(false, null)) {
            val f = Fixture()
            f.start()
            f.offer()
            f.inputCalls().single().completed(evaluation)
            f.assertPending(if (evaluation == false) TerminalPendingStatus.Rejected else TerminalPendingStatus.Unknown)
            assertEquals(evaluation == false, f.delivery.queue.state.canRetry)
            assertTrue(f.timers.single().canceled)
        }
    }

    @Test fun transportRefusalIsRetryableButExceptionIsUncertain() {
        for (throws in listOf(false, true)) {
            val f = Fixture()
            f.start()
            f.sendResult = false
            f.sendThrows = throws
            f.offer()
            assertFalse(f.commit())
            f.assertPending(if (throws) TerminalPendingStatus.Unknown else TerminalPendingStatus.Rejected)
            assertEquals(!throws, f.delivery.queue.state.canRetry)
            assertTrue(f.sent.isEmpty())
        }
    }

    @Test fun invalidBatchCannotEnterTransport() {
        for (bytes in listOf(byteArrayOf(), ByteArray(TerminalInputDelivery.MAX_BATCH_BYTES + 1))) {
            val f = Fixture()
            f.start()
            f.offer()
            assertFalse(f.commit(bytes = bytes))
            f.assertPending(TerminalPendingStatus.Rejected)
            assertTrue(f.sent.isEmpty())
        }
    }

    @Test fun synchronousCommitWinsOverLateEvaluationFailure() {
        val f = Fixture()
        val lease = f.start()
        f.onInput = { call ->
            val id = f.delivery.queue.pendingInput().single().id
            assertTrue(f.delivery.commit(lease.token, id, byteArrayOf(1)))
            call.completed(false)
            false
        }
        assertTrue(f.delivery.queue.offer(lease, TerminalInputAction.Commit("x")))
        assertEquals(0, f.delivery.queue.state.pending)
        assertEquals(1, f.sent.size)
        assertTrue(f.timers.single().canceled)
    }

    @Test fun immediateTimerDoesNotPostAndReturnedCancellationIsClosed() {
        val f = Fixture()
        f.start()
        f.timerImmediate = true
        f.offer()
        f.assertPending(TerminalPendingStatus.Unknown)
        assertTrue(f.timers.single().canceled)
        assertTrue(f.inputCalls().isEmpty())
    }

    @Test fun scheduleOrEncodeFailureDoesNotPostInput() {
        for (encoding in listOf(false, true)) {
            val f = Fixture()
            f.start()
            f.encodeThrows = encoding
            f.timerThrows = !encoding
            f.offer()
            f.assertPending(TerminalPendingStatus.Rejected)
            assertTrue(f.inputCalls().isEmpty())
            assertTrue(f.sent.isEmpty())
        }
    }

    @Test fun postingRefusalAndExceptionRemainDistinct() {
        for (throws in listOf(false, true)) {
            val f = Fixture()
            f.start()
            f.onInput = { if (throws) error("posting may have happened") else false }
            f.offer()
            f.assertPending(if (throws) TerminalPendingStatus.Unknown else TerminalPendingStatus.Rejected)
            assertEquals(!throws, f.delivery.queue.state.canRetry)
            assertTrue(f.timers.single().canceled)
            assertTrue(f.sent.isEmpty())
        }
    }

    @Test fun currentLeaseAnnouncementFailureDisablesUntilPageReady() {
        val f = Fixture()
        f.start()
        f.calls.single().completed(false)
        assertNull(f.delivery.queue.state.lease)
        assertNotNull(f.delivery.input.error)
        assertNull(f.delivery.updateHost(f.host, true))
        f.delivery.pageReady()
        assertNotNull(f.delivery.queue.state.lease)
    }

    @Test fun explicitRetryHasNewIdentityAndOldCallbackCannotSend() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        f.inputCalls().single().completed(false)
        assertTrue(f.delivery.queue.retryRejected())
        val retryId = f.delivery.queue.pendingInput().single().id
        assertNotEquals(id, retryId)
        assertFalse(f.delivery.commit(lease.token, id, byteArrayOf(1)))
        assertTrue(f.delivery.commit(lease.token, retryId, byteArrayOf(2)))
        assertArrayEquals(byteArrayOf(2), f.sent.single())
    }

    @Test fun cancellationReentryCannotSendAfterHostRetirement() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        f.timers.single().onCancel = { f.delivery.updateHost(f.host, false) }
        assertFalse(f.delivery.commit(lease.token, id, byteArrayOf(1)))
        assertTrue(f.sent.isEmpty())
        f.assertPending(TerminalPendingStatus.Unknown)
    }

    @Test fun admissionReentryCannotSendAfterHostRetirement() {
        val f = Fixture()
        val lease = f.start()
        val id = f.offer()
        f.admission = {
            f.delivery.updateHost(f.host, false)
            true
        }
        assertFalse(f.delivery.commit(lease.token, id, byteArrayOf(1)))
        assertTrue(f.sent.isEmpty())
        f.assertPending(TerminalPendingStatus.Unknown)
    }
}
