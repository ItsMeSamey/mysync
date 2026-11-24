package com.smallthingz.centeral.network

import org.junit.Assert.*
import org.junit.Test
import java.util.ArrayDeque
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

class EndpointDnsPumpTest {
    private class Front : EndpointDnsFrontend {
        override val address = "100.127.255.254"
        val queries = ArrayDeque<EndpointDnsRequest>()
        val packets = ArrayDeque<ByteArray>()
        val answers = mutableListOf<Pair<Long, ByteArray>>()
        val failures = mutableListOf<Long>()
        var ingests = 0
        var stopped = 0
        var stopThrows = false
        var disposition = EndpointDnsIngress.Consumed
        override fun ingest(packet: ByteArray): EndpointDnsIngress { ingests++; return disposition }
        override fun nextQuery() = queries.poll()
        override fun answer(token: Long, bytes: ByteArray): Boolean { answers.add(token to bytes.copyOf()); return true }
        override fun fail(token: Long): Boolean { failures.add(token); return true }
        override fun pollPacket() = packets.poll()
        override fun stop() { stopped++; if (stopThrows) error("original stop pending") }
    }
    private class Upstream : EndpointDnsUpstream {
        val questions = mutableListOf<ByteArray>()
        val results = ArrayDeque<EndpointDnsResult>()
        var stops = 0
        var cleanupAttempts = 0
        var closed = true
        override fun submit(question: ByteArray): Long { questions.add(question.copyOf()); return questions.size.toLong() }
        override fun poll() = results.poll()
        override fun requestStop() { stops++ }
        override fun finishStop(): Boolean { cleanupAttempts++; return closed }
    }
    companion object {
        private fun query(name: String): ByteArray {
            val bytes = mutableListOf<Byte>(0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0)
            name.split('.').forEach { bytes.add(it.length.toByte()); bytes.addAll(it.toByteArray().toList()) }
            bytes.addAll(listOf<Byte>(0, 0, 1, 0, 1))
            return bytes.toByteArray()
        }
        private fun answer(query: ByteArray) = query.copyOf().also { it[2] = 0x81.toByte(); it[3] = 0x80.toByte() }
        private fun packet(dns: Boolean = true) = ByteArray(28).also {
            it[0] = 0x45; it[16] = 100; it[17] = 127; it[18] = 0xff.toByte(); it[19] = if (dns) 0xfe.toByte() else 1
        }
        private fun rejected(block: () -> Unit) {
            try { block(); fail("expected original owner rejection") } catch (_: IllegalStateException) { }
        }
    }
    @Test fun onlyExactSyntheticDestinationEntersFrontendAndMalformedDnsNeverForwards() {
        val f = Front(); val u = Upstream()
        val pump = EndpointDnsPump(f, u, ::answer, {}, { true })
        assertEquals(EndpointDnsIngress.NotDns, pump.ingest(packet(false)))
        assertEquals(0, f.ingests)
        f.disposition = EndpointDnsIngress.NotDns
        assertEquals(EndpointDnsIngress.Consumed, pump.ingest(packet()))
        assertEquals(1, f.ingests)
        f.disposition = EndpointDnsIngress.Backpressure
        assertEquals(EndpointDnsIngress.Backpressure, pump.ingest(packet()))
        assertTrue(pump.finishStop())
    }
    @Test fun reservedNamesOnlyUseOriginalLocalLeaseWhileOrdinaryQuestionsUseUpstream() {
        val f = Front(); val u = Upstream(); val local = mutableListOf<ByteArray>()
        val pump = EndpointDnsPump(f, u, { local.add(it); answer(it) }, {}, { true })
        f.queries.add(EndpointDnsRequest(5, query("foreign.CENTERAL.Internal")))
        pump.step { true }
        assertEquals(1, local.size); assertTrue(u.questions.isEmpty()); assertEquals(5L, f.answers.single().first)
        val ordinary = query("example.test")
        f.queries.add(EndpointDnsRequest(6, ordinary)); pump.step { true }
        assertArrayEquals(ordinary, u.questions.single())
        u.results.add(EndpointDnsResult.Answer(1, answer(ordinary))); pump.step { true }
        assertEquals(6L, f.answers.last().first)
        assertTrue(pump.finishStop())
    }
    @Test fun originalRetirementDuringLocalAnswerCannotPublishResponseOrPacket() {
        val f = Front(); val u = Upstream(); var current = true
        val pump = EndpointDnsPump(f, u, { current = false; answer(it) }, { check(current) }, { current })
        f.queries.add(EndpointDnsRequest(1, query("x.centeral.internal")))
        f.packets.add(packet())
        var writes = 0
        rejected { pump.step { writes++; true } }
        assertTrue(f.answers.isEmpty()); assertEquals(0, writes)
        assertTrue(pump.finishStop())
    }
    @Test fun backpressureRetainsExactPacketButStopDiscardsIt() {
        val f = Front(); val u = Upstream()
        val expected = packet(); f.packets.add(expected)
        val pump = EndpointDnsPump(f, u, ::answer, {}, { true })
        var first: ByteArray? = null
        assertFalse(pump.step { first = it; false })
        assertTrue(pump.step { assertSame(first, it); true })
        f.packets.add(packet()); assertFalse(pump.step { false })
        pump.requestStop()
        rejected { pump.step { fail("post-Stop write"); true } }
        assertTrue(pump.finishStop())
    }
    @Test fun cleanupRetainsOriginalFrontendAndUpstreamFailures() {
        val f = Front(); val u = Upstream()
        val pump = EndpointDnsPump(f, u, ::answer, {}, { true })
        f.stopThrows = true
        assertFalse(pump.finishStop())
        assertEquals(1, u.cleanupAttempts)
        assertNotNull(pump.cleanupProblem())
        f.stopThrows = false; u.closed = false
        assertFalse(pump.finishStop()); assertEquals(2, f.stopped)
        u.closed = true
        assertTrue(pump.finishStop()); assertEquals(2, f.stopped)
        assertNull(pump.cleanupProblem())
    }
    @Test fun stopWaitsForAdmittedWriteAndPreventsLaterWrites() {
        val f = Front(); val u = Upstream(); f.packets.add(packet())
        val pump = EndpointDnsPump(f, u, ::answer, {}, { true })
        val entered = CountDownLatch(1); val release = CountDownLatch(1)
        val stopping = CountDownLatch(1); val stopped = CountDownLatch(1)
        val failure = AtomicReference<Throwable?>()
        val writer = Thread {
            try { pump.step { entered.countDown(); check(release.await(5, TimeUnit.SECONDS)); true } }
            catch (problem: Throwable) { failure.set(problem) }
        }
        val stopper = Thread {
            try { stopping.countDown(); pump.requestStop(); stopped.countDown() }
            catch (problem: Throwable) { failure.set(problem) }
        }
        writer.start()
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS)); stopper.start()
            assertTrue(stopping.await(5, TimeUnit.SECONDS))
            assertEquals(1L, stopped.count)
        } finally { release.countDown(); writer.join(5_000); if (stopper.state != Thread.State.NEW) stopper.join(5_000) }
        assertFalse(writer.isAlive); assertFalse(stopper.isAlive)
        failure.get()?.let { throw AssertionError("owned write/Stop failed", it) }
        assertEquals(0L, stopped.count)
        rejected { pump.step { fail("late write"); true } }
        assertTrue(pump.finishStop())
    }
    @Test fun displayNamesUseFullStableIdentityEncoding() {
        val name = endpointDeviceHostname("00".repeat(32), "ff".repeat(32))
        assertEquals("d-${"7".repeat(51)}q.a-${"a".repeat(52)}.centeral.internal", name)
        assertEquals(name, endpointDeviceHostname("00".repeat(32), "FF".repeat(32)))
        assertNull(endpointDeviceHostname("00".repeat(31), "ff".repeat(32)))
        assertNull(endpointDeviceHostname("zz".repeat(32), "ff".repeat(32)))
    }
}
