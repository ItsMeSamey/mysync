package com.smallthingz.centeral.network

import android.app.Application
import android.os.ParcelFileDescriptor
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Real slot, pump, owned descriptor and writer-join helper; no VPN/JNI/network operation. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, application = Application::class, sdk = [35])
class EndpointDnsSlotCleanupTest {
    private enum class Failure { PendingUpstream, ThrowingUpstream, ThrowingFrontend }
    private class Front : EndpointDnsFrontend {
        override val address = "100.127.0.1"
        var stops = 0
        var stopThrows = false
        var packet: ByteArray? = ByteArray(28).also { it[0] = 0x45 }
        override fun ingest(packet: ByteArray) = error("No input in this cleanup fixture")
        override fun nextQuery(): EndpointDnsRequest? = null
        override fun answer(token: Long, bytes: ByteArray) = error("No answer in this cleanup fixture")
        override fun fail(token: Long) = error("No query in this cleanup fixture")
        override fun pollPacket(): ByteArray? = packet.also { packet = null }
        override fun stop() { stops++; if (stopThrows) error("Original native stop is unresolved") }
    }
    private class Upstream : EndpointDnsUpstream {
        var cleanupAttempts = 0
        var closed = true
        var throws = false
        override fun submit(question: ByteArray) = error("No DNS query in this cleanup fixture")
        override fun poll(): EndpointDnsResult? = null
        override fun requestStop() = Unit
        override fun finishStop(): Boolean {
            cleanupAttempts++
            if (throws) error("Original platform cancellation is unresolved")
            return closed
        }
    }
    @Test fun pendingDnsDoesNotKeepJoinedWritersDescriptorOpen() = cleanup(Failure.PendingUpstream)
    @Test fun throwingDnsDoesNotKeepJoinedWritersDescriptorOpen() = cleanup(Failure.ThrowingUpstream)
    @Test fun originalFrontendFailureRetainsDebtWhileDescriptorCloses() = cleanup(Failure.ThrowingFrontend)

    private fun cleanup(problem: Failure) {
        val application = RuntimeEnvironment.getApplication()
        val owner = VpnOwner("a".repeat(64), 1, "b".repeat(64))
        val binding = JSONObject().put("account", owner.account).put("provider_generation", owner.providerGeneration)
            .put("owner", "c".repeat(32))
        val enrollment = MeshVpnEnrollment(owner, binding, 1, listOf("d".repeat(64)))
        val slot = VpnSlot(application, owner, VpnRole.Mesh(enrollment, deviceNames = true))
        val frontend = Front()
        val upstream = Upstream()
        val pump = EndpointDnsPump(frontend, upstream, { error("No local answer in this fixture") }, {}, { true })
        slot.endpointDns = pump
        val descriptors = ParcelFileDescriptor.createPipe()
        val original = descriptors[0]
        val writer = Thread({}, "OwnedDnsCleanupFixture")
        var nativeAcknowledgments = 0
        var writes = 0
        try {
            slot.installTun(original)
            // Retain one nonblocking output before Stop; cleanup never writes it.
            assertFalse(pump.step { writes++; false })
            assertEquals(1, writes)
            writer.start(); writer.join(5_000); assertFalse(writer.isAlive)
            slot.meshWriter = writer
            slot.disabled.set(true)
            slot.failure = "Preserved earlier operation failure"
            when (problem) {
                Failure.PendingUpstream -> upstream.closed = false
                Failure.ThrowingUpstream -> upstream.throws = true
                Failure.ThrowingFrontend -> frontend.stopThrows = true
            }
            try {
                retireMeshWriter(writer, slot::closePacketResources) { nativeAcknowledgments++ }
                fail("Unresolved DNS cleanup cannot acknowledge the original native owner")
            } catch (_: IllegalStateException) { }
            assertTrue(slot.noDescriptors())
            assertNull(slot.tun.get())
            try { original.fd; fail("The original descriptor remains open") } catch (_: IllegalStateException) { }
            assertSame(pump, slot.endpointDns)
            assertEquals(0, nativeAcknowledgments)
            assertEquals(1, writes)
            assertEquals(1, upstream.cleanupAttempts)
            assertTrue(slot.failure!!.startsWith("Preserved earlier operation failure"))
            assertTrue(slot.failure!!.contains("DNS"))
            assertFalse(slot.sessionClosed)
            val retainedFailure = slot.failure

            upstream.closed = true; upstream.throws = false; frontend.stopThrows = false
            retireMeshWriter(writer, slot::closePacketResources) { nativeAcknowledgments++ }
            assertNull(slot.endpointDns)
            assertTrue(slot.noDescriptors())
            assertEquals(1, nativeAcknowledgments)
            assertEquals(2, upstream.cleanupAttempts)
            assertEquals(if (problem == Failure.ThrowingFrontend) 2 else 1, frontend.stops)
            assertEquals(retainedFailure, slot.failure)
            assertEquals(1, writes)
            // A local callback count is not an actual JNI/Provider cleanup receipt.
            assertFalse(slot.sessionClosed)
        } finally {
            upstream.closed = true; upstream.throws = false; frontend.stopThrows = false
            writer.join(5_000)
            assertFalse(writer.isAlive)
            try { slot.closePacketResources() }
            finally { descriptors.forEach { it.close() } }
        }
    }
}
