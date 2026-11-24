package com.smallthingz.centeralssh

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.DataInputStream
import java.io.DataOutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/** Advertisement/client contract tests, not PTY execution or transport negotiation evidence. */
class TerminalProtocolClientTest {
    @Test fun missingAndExplicitNullAdvertisementsKeepLegacyCompatibility() {
        for (record in listOf(record(), record().put("terminal_protocol", JSONObject.NULL))) {
            val host = parsed(record)
            assertNull(host.terminalProtocol)
            assertEquals(TerminalProtocol.LEGACY, TerminalProtocol.fromAdvertisement(host.terminalProtocol))
            assertEquals(account, host.localAccountId)
            assertEquals(providerGeneration, host.providerGeneration)
            assertEquals("Remote shell", host.name)
        }
    }

    @Test fun exactPtyAdvertisementSurvivesRecordDecoding() {
        val host = parsed(record().put("terminal_protocol", "centeral.pty.v1"))
        assertEquals("centeral.pty.v1", host.terminalProtocol)
        assertEquals(TerminalProtocol.PTY_V1, TerminalProtocol.fromAdvertisement(host.terminalProtocol))
        assertEquals(remoteAccount, host.accountId)
        assertEquals(remoteDevice, host.deviceId)
        assertEquals("remote-tunnel", host.tunnelId)
    }

    @Test fun unknownAdvertisementsStayVisibleButOpenRejectsBeforeAnyProviderCall() {
        for (protocol in listOf("", "legacy", "centeral.pty.v2", "centeral.pty.v1 ", "CENTERAL.PTY.V1")) {
            val host = parsed(record().put("terminal_protocol", protocol))
            assertEquals(protocol, host.terminalProtocol)
            assertRejectedBeforeProvider(host)
            // Missing account ownership must not cause a premature registration on this path either.
            assertRejectedBeforeProvider(host.copy(localAccountId = null))
        }
    }

    @Test fun nonStringAdvertisementsCannotBecomeLegacyOrSupportedPty() {
        for (protocol in listOf<Any>(false, true, 1, 1.5, JSONArray(), JSONObject())) {
            val host = parsed(record().put("terminal_protocol", protocol))
            assertNotNull("An invalid present advertisement must not become legacy", host.terminalProtocol)
            assertNotEquals("centeral.pty.v1", host.terminalProtocol)
            assertRejectedBeforeProvider(host)
        }
    }

    @Test fun admittedLocalForwardRetainsExactLegacyOrPtyProtocolAndOwnedLifetime() {
        for (protocol in listOf(null, "centeral.pty.v1")) {
            val host = parsed(record().apply {
                if (protocol != null) put("terminal_protocol", protocol)
            })
            LeasePeer(host).use { peer ->
                val operations = mutableListOf<String>()
                val client = CenteralClient { method, requestJson, expectedAccount, expectedProviderGeneration ->
                    assertEquals("request_for_owner", method)
                    assertEquals(account, expectedAccount)
                    assertEquals(providerGeneration, expectedProviderGeneration)
                    val request = JSONObject(requestJson)
                    val operation = request.getString("operation")
                    operations += operation
                    val data = when (operation) {
                        "register_app" -> JSONObject()
                        "get_stream_control_version" -> JSONObject().put("version", 1)
                        "prepare_controlled_local_forward" -> {
                            assertEquals(host.tunnelId, request.getString("tunnel_id"))
                            assertEquals(remoteAccount, request.getJSONObject("target").getString("public_key"))
                            assertEquals(remoteDevice, request.getJSONObject("target").getString("device_id"))
                            peer.prepared()
                        }
                        "close_local_forward" -> {
                            assertEquals("forward-one", request.getString("forward_id"))
                            JSONObject()
                        }
                        else -> error("Unexpected provider operation: " + operation)
                    }
                    JSONObject().put("result",
                        if (operation == "get_stream_control_version") "stream_control_version" else "ok")
                        .put("data", data).put("provider_generation", providerGeneration).toString()
                }
                val forward = client.open(host)
                AutoCloseable { client.close(forward) }.use {
                    assertEquals(protocol, forward.terminalProtocol)
                    assertEquals(account, forward.accountId)
                    assertEquals(providerGeneration, forward.providerGeneration)
                    assertEquals("forward-one", forward.id)
                    assertEquals(TerminalProtocol.fromAdvertisement(host.terminalProtocol),
                        TerminalProtocol.fromAdvertisement(forward.terminalProtocol))
                    assertFalse(checkNotNull(forward.lifetimeLease).isClosed)
                    assertEquals(listOf("register_app", "get_stream_control_version",
                        "prepare_controlled_local_forward"), operations)
                }
                assertTrue(checkNotNull(forward.lifetimeLease).isClosed)
                peer.awaitClosed()
                assertEquals(listOf("register_app", "get_stream_control_version",
                    "prepare_controlled_local_forward", "close_local_forward"), operations)
            }
        }
    }

    private fun assertRejectedBeforeProvider(host: HostRecord) {
        var calls = 0
        val client = CenteralClient { _, _, _, _ ->
            calls++
            error("Unsupported protocol must not reach provider registration or admission")
        }
        val failure = assertThrows(IllegalArgumentException::class.java) { client.open(host) }
        assertTrue(failure.message.orEmpty().contains("terminal protocol"))
        assertEquals(0, calls)
    }

    /** The only endpoint is an ephemeral loopback listener owned and joined by this fixture. */
    private class LeasePeer(host: HostRecord) : AutoCloseable {
        private val server = ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).apply {
            soTimeout = 3_000
        }
        private val accepted = AtomicReference<Socket?>()
        private val worker = Executors.newSingleThreadExecutor()
        private var completionObserved = false
        private val result = worker.submit<Unit> {
            server.accept().use { socket ->
                accepted.set(socket)
                socket.soTimeout = 3_000
                val input = DataInputStream(socket.getInputStream())
                val auth = ByteArray(32)
                input.readFully(auth)
                assertArrayEquals(ByteArray(32) { 0xcc.toByte() }, auth)
                val frame = JSONObject().put("type", "ready").put("generation", "generation-one")
                    .put("forward", JSONObject().put("id", "forward-one").put("session_id", "session-one")
                        .put("stream_control_v1", true).put("host", "127.0.0.1").put("port", server.localPort)
                        .put("tunnel_id", host.tunnelId).put("target", CenteralClient.forwardTarget(host, account)))
                    .toString().encodeToByteArray()
                val output = DataOutputStream(socket.getOutputStream())
                output.writeInt(frame.size)
                output.write(frame)
                output.flush()
                assertEquals("Explicit client close must release the lifetime", -1, input.read())
            }
        }

        fun prepared() = JSONObject().put("forward_id", "forward-one").put("session_id", "session-one")
            .put("generation", "generation-one").put("admission_timeout_ms", 2_000)
            .put("lease", JSONObject().put("port", server.localPort).put("capability", "c".repeat(64)))

        fun awaitClosed() {
            result.get(5, TimeUnit.SECONDS)
            completionObserved = true
        }

        override fun close() {
            try {
                accepted.get()?.close()
            } finally {
                try {
                    server.close()
                } finally {
                    worker.shutdownNow()
                    assertTrue("Owned lifetime worker must terminate", worker.awaitTermination(5, TimeUnit.SECONDS))
                }
            }
            // Preserve a background assertion as a secondary failure if the main test already failed.
            if (!completionObserved) result.get(5, TimeUnit.SECONDS)
        }
    }

    companion object {
        private val account = "a".repeat(64)
        private val remoteAccount = "b".repeat(64)
        private val currentDevice = "1".repeat(64)
        private val remoteDevice = "2".repeat(64)
        private val providerGeneration = "e".repeat(64)

        private fun record() = JSONObject().put("active", true).put("service_id", "remote-service")
            .put("name", "Remote shell").put("account_id", remoteAccount).put("device_id", remoteDevice)
            .put("device_name", "Remote device").put("tunnel_id", "remote-tunnel")

        private fun parsed(record: JSONObject): HostRecord {
            val bytes = JSONArray().apply {
                record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) }
            }
            return checkNotNull(CenteralClient.parseHostRecord(bytes, currentDevice, account, providerGeneration))
        }
    }
}
