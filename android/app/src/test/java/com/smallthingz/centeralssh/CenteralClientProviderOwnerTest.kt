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

/** Client owner contract against an injected Provider; native Provider atomicity is tested separately. */
class CenteralClientProviderOwnerTest {
    @Test fun discoveryCapturesOneLocalProviderAndScopesEverySubsequentOperation() {
        val provider = Provider()
        val host = provider.client().discover(account).single()

        assertEquals(account, host.localAccountId)
        assertEquals(firstProvider, host.providerGeneration)
        assertEquals(secondProvider, provider.record.getString("provider_generation"))
        assertEquals(listOf("get_identity", "register_app", "list_devices", "list_resources", "kv_get"),
            provider.calls.map { it.operation })
        assertEquals("request", provider.calls.first().method)
        assertNull(provider.calls.first().account)
        assertNull(provider.calls.first().provider)
        provider.calls.drop(1).forEach { assertOwner(it, firstProvider) }
        assertEquals(listOf("register_app"), provider.effects)
    }

    @Test fun restartAfterIdentityCaptureRejectsRegistrationBeforeAnyEffect() {
        val provider = Provider().apply {
            afterReply = { call ->
                if (call.operation == "get_identity") currentProvider = secondProvider
            }
        }

        val failure = assertThrows(ProviderRequestFailure::class.java) {
            provider.client().discover(account)
        }

        assertEquals("provider_changed", failure.code)
        assertEquals(listOf("get_identity", "register_app"), provider.calls.map { it.operation })
        assertOwner(provider.calls.last(), firstProvider)
        assertTrue(provider.effects.isEmpty())
    }

    @Test fun queuedOpenFromEarlierDiscoveryCannotRegisterOrPrepareOnTheRestartedProvider() {
        val provider = Provider()
        val client = provider.client()
        val retainedHost = client.discover(account).single()
        provider.clearRecordedCalls()
        provider.currentProvider = secondProvider

        val failure = assertThrows(ProviderRequestFailure::class.java) { client.open(retainedHost) }

        assertEquals("provider_changed", failure.code)
        assertEquals(account, retainedHost.localAccountId)
        assertEquals(firstProvider, retainedHost.providerGeneration)
        assertEquals(listOf("register_app"), provider.calls.map { it.operation })
        assertOwner(provider.calls.single(), firstProvider)
        assertTrue(provider.effects.isEmpty())
    }

    @Test fun missingIdentityGenerationRejectsLegacyProvidersBeforeRegistration() {
        for (marker in listOf(null, JSONObject.NULL, "")) {
            val provider = Provider().apply { responseGeneration = { marker } }

            val failure = assertThrows(IllegalStateException::class.java) {
                provider.client().discover(account)
            }

            assertTrue(failure.message.orEmpty().contains("Provider-instance"))
            assertEquals(listOf("get_identity"), provider.calls.map { it.operation })
            assertTrue(provider.effects.isEmpty())
        }
    }

    @Test fun unsupportedOwnerMethodNeverFallsBackToAccountOnlyOrUnscopedMutation() {
        for (unsupported in listOf(UnsupportedOwner.NULL_RESPONSE, UnsupportedOwner.UNKNOWN_METHOD)) {
            val provider = Provider().apply { unsupportedOwner = unsupported }

            val failure = assertThrows(IllegalStateException::class.java) {
                provider.client().discover(account)
            }

            assertTrue(failure.message.orEmpty().contains("Provider-instance"))
            if (unsupported == UnsupportedOwner.UNKNOWN_METHOD) {
                assertTrue(failure.cause is IllegalArgumentException)
            }
            assertEquals(listOf("request", "request_for_owner"), provider.calls.map { it.method })
            assertEquals(listOf("get_identity", "register_app"), provider.calls.map { it.operation })
            assertOwner(provider.calls.last(), firstProvider)
            assertTrue(provider.effects.isEmpty())
        }
    }

    @Test fun successfulScopedReplyMustConfirmTheCapturedGenerationBeforeContinuing() {
        for (operation in listOf("register_app", "list_devices", "kv_get")) {
            for (marker in listOf(null, secondProvider)) {
                val provider = Provider().apply {
                    responseGeneration = { call ->
                        if (call.operation == operation) marker else currentProvider
                    }
                }

                val failure = assertThrows(IllegalStateException::class.java) {
                    provider.client().discover(account)
                }

                assertTrue(failure.message.orEmpty().contains("confirm ownership"))
                assertEquals(operation, provider.calls.last().operation)
                assertEquals(1, provider.calls.count { it.operation == operation })
                provider.calls.drop(1).forEach { assertOwner(it, firstProvider) }
                assertFalse(provider.calls.any { it.operation == "prepare_controlled_local_forward" })
                // An unconfirmed success may already have taken effect; the client must not replay it.
                assertEquals(listOf("register_app"), provider.effects)
            }
        }
    }

    @Test fun remoteRecordMetadataCannotSupplyAMissingLocalProviderOwner() {
        val provider = Provider()
        val host = checkNotNull(CenteralClient.parseHostRecord(
            bytes(provider.record), localDevice, account,
        ))
        assertNull(host.providerGeneration)

        val failure = assertThrows(IllegalStateException::class.java) { provider.client().open(host) }

        assertTrue(failure.message.orEmpty().contains("Refresh remote shells"))
        assertTrue(provider.calls.isEmpty())
        assertTrue(provider.effects.isEmpty())
    }

    @Test fun cleanupAfterSameAccountRestartKeepsTheOriginalOwnerAndClosesItsLifetime() {
        val provider = Provider()
        val client = provider.client()
        val host = client.discover(account).single()
        LeasePeer(host).use { peer ->
            provider.prepared = peer.prepared()
            val forward = client.open(host)
            AutoCloseable { forward.lifetimeLease?.close() }.use {
                assertEquals(firstProvider, forward.providerGeneration)
                assertEquals(account, forward.accountId)
                assertFalse(checkNotNull(forward.lifetimeLease).isClosed)
                provider.clearRecordedCalls()
                provider.currentProvider = secondProvider

                val failure = assertThrows(ProviderRequestFailure::class.java) { client.close(forward) }

                assertEquals("provider_changed", failure.code)
                assertTrue(checkNotNull(forward.lifetimeLease).isClosed)
                val cleanup = provider.calls.single()
                assertEquals("close_local_forward", cleanup.operation)
                assertEquals(forward.id, cleanup.request.getString("forward_id"))
                assertOwner(cleanup, firstProvider)
                assertTrue(provider.effects.isEmpty())
                peer.awaitClosed()
            }
        }
    }

    private enum class UnsupportedOwner { NONE, NULL_RESPONSE, UNKNOWN_METHOD }

    private data class Call(
        val method: String,
        val request: JSONObject,
        val account: String?,
        val provider: String?,
    ) {
        val operation: String get() = request.getString("operation")
    }

    /** Only the fake's matching owner boundary admits a recorded effect. */
    private class Provider {
        var currentProvider = firstProvider
        var unsupportedOwner = UnsupportedOwner.NONE
        var responseGeneration: (Call) -> Any? = { currentProvider }
        var afterReply: (Call) -> Unit = {}
        var prepared = JSONObject()
        val calls = mutableListOf<Call>()
        val effects = mutableListOf<String>()
        // Remote service metadata must never establish this client's local Provider ownership.
        val record = JSONObject().put("active", true).put("service_id", "remote-service")
            .put("name", "Remote shell").put("account_id", remoteAccount).put("device_id", remoteDevice)
            .put("device_name", "Remote device").put("tunnel_id", "remote-tunnel")
            .put("provider_generation", secondProvider)

        fun clearRecordedCalls() { calls.clear(); effects.clear() }

        fun client() = CenteralClient { method, json, expectedAccount, expectedProvider ->
            val call = Call(method, JSONObject(json), expectedAccount, expectedProvider)
            calls += call
            if (method == "request") {
                assertEquals("get_identity", call.operation)
                assertNull(expectedAccount)
                assertNull(expectedProvider)
            } else {
                assertEquals("Outgoing owner requests must never fall back", "request_for_owner", method)
                when (unsupportedOwner) {
                    UnsupportedOwner.NULL_RESPONSE -> return@CenteralClient null
                    UnsupportedOwner.UNKNOWN_METHOD -> throw IllegalArgumentException("unknown Centeral IPC method")
                    UnsupportedOwner.NONE -> Unit
                }
                if (expectedAccount != account) return@CenteralClient errorReply("account_changed")
                if (expectedProvider != currentProvider) return@CenteralClient errorReply("provider_changed")
            }
            val data: Any = when (call.operation) {
                "get_identity" -> JSONObject().put("public_key", account)
                "register_app" -> {
                    effects += call.operation
                    JSONObject()
                }
                "list_devices" -> JSONArray().put(
                    JSONObject().put("id", localDevice).put("current", true))
                "list_resources" -> JSONArray().put(JSONObject().put("kind", "key_value")
                    .put("key", JSONObject().put("app_id", CenteralClient.APP_ID)
                        .put("resource_id", "remote-resource")))
                "kv_get" -> bytes(record)
                "get_stream_control_version" -> JSONObject().put("version", 1)
                "prepare_controlled_local_forward" -> {
                    effects += call.operation
                    prepared
                }
                "close_local_forward" -> {
                    effects += call.operation
                    JSONObject()
                }
                else -> error("Unexpected fixture operation: " + call.operation)
            }
            val result = if (call.operation == "get_stream_control_version") "stream_control_version" else "ok"
            val response = JSONObject().put("result", result).put("data", data).apply {
                responseGeneration(call)?.let { put("provider_generation", it) }
            }.toString()
            afterReply(call)
            response
        }
    }

    /** Only this test-owned ephemeral loopback listener is used; the actual worker is joined. */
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
                val frame = JSONObject().put("type", "ready").put("generation", "lease-generation")
                    .put("forward", JSONObject().put("id", "forward-one").put("session_id", "session-one")
                        .put("stream_control_v1", true).put("host", "127.0.0.1").put("port", server.localPort)
                        .put("tunnel_id", host.tunnelId).put("target", CenteralClient.forwardTarget(host, account)))
                    .toString().encodeToByteArray()
                val output = DataOutputStream(socket.getOutputStream())
                output.writeInt(frame.size)
                output.write(frame)
                output.flush()
                assertEquals("Local lease must close even if the old Provider cannot clean up", -1, input.read())
            }
        }

        fun prepared() = JSONObject().put("forward_id", "forward-one").put("session_id", "session-one")
            .put("generation", "lease-generation").put("admission_timeout_ms", 2_000)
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
            if (!completionObserved) result.get(5, TimeUnit.SECONDS)
        }
    }

    companion object {
        private val account = "a".repeat(64)
        private val remoteAccount = "b".repeat(64)
        private val localDevice = "1".repeat(64)
        private val remoteDevice = "2".repeat(64)
        private val firstProvider = "d".repeat(64)
        private val secondProvider = "e".repeat(64)

        private fun assertOwner(call: Call, provider: String) {
            assertEquals("request_for_owner", call.method)
            assertEquals(account, call.account)
            assertEquals(provider, call.provider)
        }

        private fun bytes(record: JSONObject) = JSONArray().apply {
            record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) }
        }

        // Errors intentionally carry no generation marker, matching the Provider response contract.
        private fun errorReply(code: String) = JSONObject().put("result", "error")
            .put("data", JSONObject().put("code", code).put("message", code)).toString()
    }
}
