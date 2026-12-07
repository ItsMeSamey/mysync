package com.smallthingz.centeral.network

import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AndroidExitSystemDnsOwnershipTest {
    @Test fun cancellationDoesNotNeedAPhantomCallbackAndLateCompletionCannotReplaceCurrentToken() {
        val calls = mutableListOf<Call>()
        val owner = owner(calls)
        assertEquals(100L, owner.submit(question, 100))
        assertNull(owner.poll(100))
        owner.cancelOwned(100)
        assertEquals(1, calls[0].cancels)
        assertFalse(owner.owns(100))
        assertTrue(runCatching { owner.submit(question, 100) }.isFailure)
        assertEquals(101L, owner.submit(question, 101))
        calls.last().reply(answer)
        calls.first().reply(answer) // Android is permitted to deliver a late callback.
        assertNull(owner.poll(100))
        assertArrayEquals(answer, (owner.poll(101) as EndpointDnsResult.Answer).bytes)
        assertNull(owner.poll(101))
        assertTrue(owner.finishStop())
    }

    @Test fun sameNetworkAddressButDifferentPrivatePolicyFencesQueuedAnswerAndOutstandingCall() {
        val captured = AndroidExitDnsSelection(listOf("192.168.1.1"), true, "original.example")
        var live = captured
        val calls = mutableListOf<Call>()
        val owner = owner(calls) { check(live == captured) }
        assertTrue(captured.canProxy(29))
        assertFalse(captured.canProxy(28))
        assertFalse(captured.copy(privateDnsActive = false).canProxy(29))
        assertFalse(captured.toString().contains("original.example"))

        owner.submit(question, 1)
        owner.submit(question, 2)
        calls[0].reply(answer)
        live = captured.copy(privateDnsName = "replacement.example")
        assertTrue(runCatching { owner.poll(1) }.isFailure)
        assertFalse(owner.owns(1))
        assertTrue(owner.finishStop())
        assertEquals(1, calls[1].cancels)
        calls[1].reply(answer)
        assertFalse(owner.owns(2))
        assertTrue(owner.finishStop())
    }

    @Test fun failedLocalCancelKeepsTheOriginalCallUntilItReallySettles() {
        val calls = mutableListOf<Call>()
        val owner = owner(calls)
        owner.submit(question, 19)
        calls[0].cancelFails = true
        assertFalse(owner.finishStop())
        assertFalse(owner.finishStop())
        assertEquals(1, calls[0].cancels)
        calls[0].reply(answer)
        assertTrue(owner.finishStop())
        assertFalse(owner.owns(19))
    }

    @Test fun systemProxyReturnsAValidLargeAnswerWhileDeviceDnsRetainsItsOwnBound() {
        val query = question.copyOf().apply { this[size - 3] = 16 } // TXT question.
        val large = ByteArrayOutputStream().also { raw ->
            DataOutputStream(raw).use { out ->
                val headerAndQuestion = query.copyOf().apply { this[2] = 0x81.toByte(); this[7] = 1 }
                out.write(headerAndQuestion)
                out.writeShort(0xc00c) // Answer name points to the original question.
                out.writeShort(16)
                out.writeShort(1)
                out.writeInt(60)
                out.writeShort(20 * 241)
                repeat(20) {
                    out.writeByte(240)
                    out.write(ByteArray(240) { 'x'.code.toByte() })
                }
            }
        }.toByteArray()
        assertTrue(large.size in 4097..EndpointDnsQuestion.MAX_SYSTEM_PROXY_ANSWER)
        val prompt = EndpointDnsQuestion.ordinary(query)
        assertTrue(runCatching { prompt.checkedAnswer(large, 0) }.isFailure)
        assertTrue(runCatching { prompt.checkedSystemProxyAnswer(large.copyOf(8193), 0) }.isFailure)
        val calls = mutableListOf<Call>()
        val proxy = EndpointDnsQueries(newCall = { Call().also(calls::add) }, requireCurrent = {}, isOpen = { true },
            nanoTime = { 0L }, correlate = EndpointDnsQuestion::checkedSystemProxyAnswer)
        proxy.submit(query, 25L)
        calls.single().reply(large)
        assertArrayEquals(large, (proxy.poll(25) as EndpointDnsResult.Answer).bytes)
        assertTrue(proxy.finishStop())
    }

    private fun owner(calls: MutableList<Call>, ensureCurrent: () -> Unit = {}) = EndpointDnsQueries(
        newCall = { Call().also(calls::add) }, requireCurrent = ensureCurrent, isOpen = { true }, nanoTime = { 0L },
    )

    private class Call : EndpointDnsCall {
        private lateinit var complete: (EndpointDnsRawResult) -> Unit
        var cancels = 0
        var cancelFails = false
        override fun start(question: ByteArray, complete: (EndpointDnsRawResult) -> Unit) { this.complete = complete }
        override fun cancel() { cancels++; check(!cancelFails) }
        fun reply(bytes: ByteArray) { complete(EndpointDnsRawResult.Answer(bytes, 0)) }
    }

    private companion object {
        val question = byteArrayOf(0, 11, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 97, 0, 0, 1, 0, 1)
        val answer = question.copyOf().apply { this[2] = 0x81.toByte() }
    }
}
