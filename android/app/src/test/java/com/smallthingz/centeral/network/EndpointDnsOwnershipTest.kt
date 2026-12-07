package com.smallthingz.centeral.network

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/** Pure ownership/correlation tests. These do not qualify Android DNS or Private DNS transport. */
class EndpointDnsOwnershipTest {
    private class Call : EndpointDnsCall {
        var starts = 0
        var cancels = 0
        var onStart: (Call) -> Unit = {}
        var onCancel: () -> Unit = {}
        var cancelThrows = false
        lateinit var question: ByteArray
        lateinit var complete: (EndpointDnsRawResult) -> Unit
        override fun start(question: ByteArray, complete: (EndpointDnsRawResult) -> Unit) {
            starts++
            this.question = question
            this.complete = complete
            onStart(this)
        }
        override fun cancel() { cancels++; onCancel(); if (cancelThrows) error("original listener failed") }
        fun answer(bytes: ByteArray = response(question), rcode: Int = 0) = complete(EndpointDnsRawResult.Answer(bytes, rcode))
    }
    private class Fixture {
        var current = true
        var open = true
        var now = 0L
        var configure: (Call) -> Unit = {}
        val calls = mutableListOf<Call>()
        val queries = EndpointDnsQueries(
            newCall = { Call().also { configure(it); calls.add(it) } },
            requireCurrent = { check(current) { "original lease retired" } },
            isOpen = { open },
            nanoTime = { now },
        )
    }
    companion object {
        private fun query(name: String = "example.test"): ByteArray {
            val bytes = mutableListOf<Byte>(0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0)
            name.split('.').forEach { label -> bytes.add(label.length.toByte()); bytes.addAll(label.toByteArray().toList()) }
            bytes.addAll(listOf<Byte>(0, 0, 1, 0, 1))
            return bytes.toByteArray()
        }
        private fun response(question: ByteArray, rcode: Int = 0) = question.copyOf().also {
            it[2] = 0x81.toByte(); it[3] = (0x80 or rcode).toByte()
        }
        private fun rejected(block: () -> Unit) {
            try { block(); fail("expected rejection") } catch (_: IllegalArgumentException) {
            } catch (_: IllegalStateException) { }
        }
    }

    @Test fun apiBoundaryAndEveryReservedAccountStayLocal() {
        assertFalse(endpointDnsUpstreamAvailable(26))
        assertFalse(endpointDnsUpstreamAvailable(28))
        assertTrue(endpointDnsUpstreamAvailable(29))
        val f = Fixture()
        for (name in listOf("centeral.internal", "device.other.CENTERAL.Internal", "bad-id.centeral.internal")) {
            rejected { f.queries.submit(query(name)) }
        }
        assertTrue(f.calls.isEmpty())
        f.queries.submit(query("centeral.internal.example"))
        assertEquals(1, f.calls.single().starts)
        assertTrue(f.queries.finishStop())
    }

    @Test fun inlineAnswerIsCopiedAndDeliveredOnce() {
        val f = Fixture()
        var platformAnswer: ByteArray? = null
        f.configure = { call -> call.onStart = {
            platformAnswer = response(it.question)
            it.answer(platformAnswer!!)
        } }
        val input = query()
        val token = f.queries.submit(input)
        input.fill(0)
        platformAnswer!!.fill(0)
        val answer = f.queries.poll() as EndpointDnsResult.Answer
        assertEquals(token, answer.token)
        assertArrayEquals(response(query()), answer.bytes)
        answer.bytes.fill(0)
        assertNull(f.queries.poll())
        assertTrue(f.queries.finishStop())
        assertEquals(0, f.calls.single().cancels)
    }

    @Test fun stopDuringRegistrationRetainsOriginalUntilDispatchReturns() {
        val f = Fixture()
        f.configure = { call -> call.onStart = {
            f.queries.requestStop()
            assertFalse(f.queries.finishStop())
            it.answer()
        } }
        f.queries.submit(query())
        assertNull(f.queries.poll())
        assertTrue(f.queries.finishStop())
        assertEquals(1, f.calls.single().starts)
        assertEquals(1, f.calls.single().cancels)
    }

    @Test fun callbackAfterStopCannotPublishEvenIfPlatformAlreadyConsumedResponse() {
        val f = Fixture()
        f.queries.submit(query())
        val call = f.calls.single()
        f.queries.requestStop()
        call.answer()
        assertNull(f.queries.poll())
        assertTrue(f.queries.finishStop())
        assertEquals(0, call.cancels)
    }

    @Test fun dispatchErrorAfterStopIsNotReplayedOrPublished() {
        val f = Fixture()
        f.configure = { call -> call.onStart = { f.queries.requestStop(); error("dispatch outcome unknown") } }
        assertEquals(1L, f.queries.submit(query()))
        assertNull(f.queries.poll())
        assertTrue(f.queries.finishStop())
        assertEquals(1, f.calls.single().starts)
        assertEquals(1, f.calls.single().cancels)
    }

    @Test fun timeoutCancelsOnceWithoutExpectingAndroidCallback() {
        val f = Fixture()
        val token = f.queries.submit(query())
        f.now = EndpointDnsQueries.DEADLINE_NANOS
        assertEquals(EndpointDnsResult.Failed(token, EndpointDnsFailure.TimedOut), f.queries.poll())
        assertNull(f.queries.poll())
        assertEquals(1, f.calls.single().cancels)
        assertTrue(f.queries.finishStop())
        f.calls.single().answer()
        assertNull(f.queries.poll())
    }

    @Test fun throwingCancellationStaysUnresolvedUntilActualCallback() {
        val f = Fixture()
        f.configure = { it.cancelThrows = true }
        f.queries.submit(query())
        assertFalse(f.queries.finishStop())
        assertTrue(f.queries.cancellationFailed())
        assertFalse(f.queries.finishStop())
        assertEquals(1, f.calls.single().cancels)
        f.calls.single().complete(EndpointDnsRawResult.Failed)
        assertTrue(f.queries.finishStop())
        assertFalse(f.queries.cancellationFailed())
        assertFalse(f.queries.cleanupPending())
    }

    @Test fun stopMustDrainAnAlreadyAdmittedCallback() {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val failure = AtomicReference<Throwable?>()
        val call = Call()
        val queries = EndpointDnsQueries(
            newCall = { call }, requireCurrent = {}, isOpen = { true },
            correlate = { question, bytes, rcode ->
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                question.checkedAnswer(bytes, rcode)
            },
        )
        queries.submit(query())
        val callback = Thread {
            try { call.answer() } catch (problem: Throwable) { failure.set(problem) }
        }
        callback.start()
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            assertFalse(queries.finishStop())
            assertTrue(queries.cleanupPending())
            assertEquals(1, call.cancels)
            assertNull(queries.poll())
        } finally {
            release.countDown()
            callback.join(5_000)
        }
        assertFalse("owned callback must exit", callback.isAlive)
        failure.get()?.let { throw AssertionError("callback failed", it) }
        assertTrue(queries.finishStop())
        assertNull(queries.poll())
    }

    @Test fun retiredOwnerRejectsQueuedResultAndFurtherDispatch() {
        val f = Fixture()
        f.queries.submit(query())
        f.calls.single().answer()
        f.current = false
        rejected { f.queries.poll() }
        rejected { f.queries.submit(query()) }
        assertEquals(1, f.calls.size)
        assertTrue(f.queries.finishStop())
    }

    @Test fun closedUnderlaySuppressesLateCallbackAndNewDispatch() {
        val f = Fixture()
        f.queries.submit(query())
        f.open = false
        f.calls.single().answer()
        assertNull(f.queries.poll())
        rejected { f.queries.submit(query()) }
        assertEquals(1, f.calls.sumOf { it.starts })
        assertTrue(f.queries.finishStop())
    }

    @Test fun retirementDuringCancellationCannotReleaseAnotherQueuedAnswer() {
        val f = Fixture()
        f.queries.submit(query())
        f.queries.submit(query("other.test"))
        f.calls[1].answer()
        f.calls[0].onCancel = { f.current = false }
        f.now = EndpointDnsQueries.DEADLINE_NANOS
        rejected { f.queries.poll() }
        assertEquals(2, f.calls.sumOf { it.starts })
        assertEquals(1, f.calls[0].cancels)
        assertTrue(f.queries.finishStop())
    }

    @Test fun callbackAfterDeadlineProducesTimeoutNotSuccessfulAnswer() {
        val f = Fixture()
        val token = f.queries.submit(query())
        f.now = EndpointDnsQueries.DEADLINE_NANOS + 1
        f.calls.single().answer()
        assertEquals(EndpointDnsResult.Failed(token, EndpointDnsFailure.TimedOut), f.queries.poll())
        assertTrue(f.queries.finishStop())
        assertEquals(0, f.calls.single().cancels)
    }

    @Test fun submissionFailureKeepsOriginalCancellationDebtWithoutRepeatedOutput() {
        val f = Fixture()
        f.configure = { it.cancelThrows = true; it.onStart = { error("submission failed") } }
        val token = f.queries.submit(query())
        assertEquals(EndpointDnsResult.Failed(token, EndpointDnsFailure.Submission), f.queries.poll())
        f.now = EndpointDnsQueries.DEADLINE_NANOS + 1
        assertNull(f.queries.poll())
        assertFalse(f.queries.finishStop())
        assertEquals(1, f.calls.single().starts)
        assertEquals(1, f.calls.single().cancels)
        f.calls.single().complete(EndpointDnsRawResult.Failed)
        assertTrue(f.queries.finishStop())
    }

    @Test fun capacityIncludesUndrainedAnswers() {
        val f = Fixture()
        f.configure = { it.onStart = { call -> call.answer() } }
        repeat(EndpointDnsQueries.MAX_PENDING) { f.queries.submit(query()) }
        rejected { f.queries.submit(query()) }
        assertEquals(EndpointDnsQueries.MAX_PENDING, f.calls.sumOf { it.starts })
        assertNotNull(f.queries.poll())
        f.queries.submit(query())
        assertEquals(EndpointDnsQueries.MAX_PENDING + 1, f.calls.sumOf { it.starts })
        assertTrue(f.queries.finishStop())
    }

    @Test fun mismatchedAndMalformedAnswersAreRejectedButNxDomainIsPreserved() {
        val parsed = EndpointDnsQuestion.ordinary(query())
        rejected { parsed.checkedAnswer(response(query()).also { it[0] = 0 }, 0) }
        rejected { parsed.checkedAnswer(response(query("other.test")), 0) }
        rejected { parsed.checkedAnswer(response(query(), 3), 0) }
        rejected { parsed.checkedAnswer(response(query()) + byteArrayOf(0), 0) }
        rejected { parsed.checkedAnswer(response(query()).also { it[7] = 1 }, 0) }
        rejected { parsed.checkedAnswer(ByteArray(EndpointDnsQuestion.MAX_MESSAGE + 1), 0) }
        val nx = response(query(), 3)
        assertArrayEquals(nx, parsed.checkedAnswer(nx, 3))
        val f = Fixture()
        f.queries.submit(query())
        f.calls.single().answer(response(query("other.test")))
        assertEquals(EndpointDnsResult.Failed(1, EndpointDnsFailure.InvalidResponse), f.queries.poll())
        assertTrue(f.queries.finishStop())
    }
}
