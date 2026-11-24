package com.smallthingz.centeral.network

import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class NativeVpnPacketLaneTest {
    private fun binding() = VpnPacketBinding(VpnOwner("11".repeat(32), 9, "22".repeat(32)),
        VpnOperation("33".repeat(16), 7), "owned-session", VpnExit("44".repeat(32), "device", VpnAccess.INTERNET_ONLY),
        VpnNetwork(1280, "10.4.0.2", listOf("1.1.1.1"), null), "55".repeat(16), 10)
    private fun <T> worker(block: () -> T): T {
        val executor = Executors.newSingleThreadExecutor()
        return try { executor.submit(Callable { block() }).get(5, TimeUnit.SECONDS) }
        finally { executor.shutdown(); check(executor.awaitTermination(5, TimeUnit.SECONDS)) }
    }
    private class Fake(private val binding: VpnPacketBinding) : VpnPacketNative {
        var wrongOwner = false
        var joined = false
        var stopping = false
        var backpressure = false
        var sendCalls = 0
        var stopCalls = 0
        var releaseCalls = 0
        var attachCalls = 0
        var loseAttachReply = false
        var loseReleaseReply = false
        val accepted = mutableListOf<List<ByteArray>>()
        private fun owner(): JSONObject = JSONObject().put("account_public_key", binding.owner.account)
            .put("account_generation", if (wrongOwner) 99 else binding.owner.accountGeneration)
            .put("provider_generation", binding.owner.providerGeneration).put("session_id", binding.sessionId)
            .put("operation_namespace", binding.operation.namespace).put("operation_sequence", binding.operation.sequence)
        private fun reply() = JSONObject().put("owner", owner()).put("handle", "66".repeat(16))
            .put("ready", !stopping).put("stopping", stopping).put("joined", joined)
            .put("queues_closed", joined).put("provider_lane_closed", false)
            .put("failure", if (stopping) "Original socket closed without acknowledgement" else JSONObject.NULL)
        override fun attach(request: String): String {
            attachCalls++
            val actual = JSONObject(request)
            check(actual.getJSONObject("binding").getString("session_id") == binding.sessionId)
            if (loseAttachReply) throw IllegalStateException("Simulated lost native attach reply")
            return reply().toString()
        }
        override fun send(handle: String, batch: ByteArray): String {
            sendCalls++
            if (!backpressure) accepted += VpnPacketBatch.decode(batch)
            return reply().put("queued", !backpressure).toString()
        }
        override fun poll(handle: String, maximumPackets: Int, timeoutMillis: Int) = VpnPacketBatch.encode(emptyList())
        override fun status(handle: String) = reply().toString()
        override fun retire(bindingJson: String, timeoutMillis: Int): String { stopCalls++; stopping = true; return reply().toString() }
        override fun release(handle: String): String {
            check(joined); releaseCalls++
            if (loseReleaseReply) { loseReleaseReply = false; throw IllegalStateException("Simulated lost release reply") }
            return reply().put("released", true).toString()
        }
    }
    @Test fun binaryBatchUsesFixedGoldenBytesAndRejectsBoundsAndTrailingData() {
        val golden = byteArrayOf(0x43,0x56,0x4a,0x42,1,0,0,1,0,3,0,-1,-128)
        assertArrayEquals(golden, VpnPacketBatch.encode(listOf(byteArrayOf(0,-1,-128))))
        assertArrayEquals(byteArrayOf(0,-1,-128), VpnPacketBatch.decode(golden).single())
        assertThrows(IllegalArgumentException::class.java) { VpnPacketBatch.decode(golden + byteArrayOf(0)) }
        assertThrows(IllegalArgumentException::class.java) { VpnPacketBatch.decode(golden.copyOf(golden.size - 1)) }
        assertThrows(IllegalArgumentException::class.java) { VpnPacketBatch.encode(List(17) { byteArrayOf(1) }) }
        assertThrows(IllegalArgumentException::class.java) { VpnPacketBatch.encode(listOf(ByteArray(9009))) }
    }
    @Test fun backpressureDoesNotTransferPacketsOrReplayAnAttempt() = worker {
        val binding = binding(); val fake = Fake(binding); val lane = NativeVpnPacketLane.attach(binding, fake)
        fake.backpressure = true
        assertFalse(lane.send(listOf(byteArrayOf(1,2,3))))
        assertEquals(1, fake.sendCalls); assertTrue(fake.accepted.isEmpty())
        assertThrows(IllegalArgumentException::class.java) { lane.send(List(17) { byteArrayOf(1) }) }
        assertEquals(1, fake.sendCalls)
        fake.joined = true; lane.stopAndAwait(20); lane.release()
    }
    @Test fun attachValidationFailureRetainsTheExactHandleForOrdinaryJoin() = worker {
        val binding = binding(); val fake = Fake(binding); fake.wrongOwner = true
        val failure = assertThrows(VpnPacketAttachFailure::class.java) { NativeVpnPacketLane.attach(binding, fake) }
        assertEquals(0, fake.stopCalls); assertEquals(0, fake.releaseCalls)
        fake.wrongOwner = false
        assertFalse(failure.lane.stopAndAwait(0).joined)
        assertThrows(IllegalStateException::class.java) { failure.lane.release() }
        assertEquals(0, fake.releaseCalls)
        fake.joined = true
        val closed = failure.lane.stopAndAwait(20)
        assertTrue(closed.joined && closed.queuesClosed); assertFalse(closed.providerLaneClosed)
        assertNotNull(closed.failure)
        failure.lane.release(); assertEquals(1, fake.releaseCalls)
    }
    @Test fun timeoutKeepsOwnerAndTransportFailureRemainsAfterActualLocalJoin(): Unit = worker {
        val binding = binding(); val fake = Fake(binding); val lane = NativeVpnPacketLane.attach(binding, fake)
        val pending = lane.stopAndAwait(0); assertFalse(pending.joined)
        assertThrows(IllegalStateException::class.java) { lane.release() }; assertEquals(0, fake.releaseCalls)
        fake.joined = true
        val closed = lane.stopAndAwait(20)
        assertTrue(closed.joined && closed.queuesClosed); assertFalse(closed.providerLaneClosed)
        assertEquals("Original socket closed without acknowledgement", closed.failure)
        lane.release()
        assertThrows(IllegalStateException::class.java) { lane.poll() }
    }
    @Test fun missingAttachHandleRetiresBindingWithoutReplayingAttachAndReleaseCanReconcile() = worker {
        val binding = binding(); val fake = Fake(binding); fake.loseAttachReply = true
        val failure = assertThrows(VpnPacketAttachFailure::class.java) { NativeVpnPacketLane.attach(binding, fake) }
        assertEquals(1, fake.attachCalls)
        fake.joined = true
        assertTrue(failure.lane.stopAndAwait(20).joined)
        assertEquals(1, fake.attachCalls)
        fake.loseReleaseReply = true
        assertThrows(IllegalStateException::class.java) { failure.lane.release() }
        failure.lane.release()
        assertEquals(2, fake.releaseCalls); assertEquals(1, fake.attachCalls)
    }
}
