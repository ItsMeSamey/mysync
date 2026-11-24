package com.smallthingz.centeralssh

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException
import java.net.ConnectException
import java.net.InetSocketAddress
import java.net.SocketException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/** Provider callbacks model admission; native MOBILE-lock tests cover the real atomic boundary. */
class CenteralClientAccountTest {
    @Test
    fun discoveryCapturesAnAccountAndAStaleHostCannotCreateAForwardUnderAnother() {
        val provider = Provider()
        provider.resources.put(resource("remote-resource"))
        provider.records["remote-resource"] = hostRecord()
        val client = provider.client()
        val host = client.discover().single()
        assertEquals(accountA, host.localAccountId)
        assertEquals(providerGeneration, host.providerGeneration)
        assertEquals(accountB, host.accountId)
        assertEquals(remoteDevice, host.deviceId)
        provider.current = ownerB
        val before = provider.mutations.size
        val failure = failure { client.open(host) }
        assertTrue(failure is ProviderRequestFailure)
        assertEquals("account_changed", (failure as ProviderRequestFailure).code)
        assertEquals(before, provider.mutations.size)
        assertFalse(provider.calls.any { it.operation == "prepare_controlled_local_forward" })
        assertOwnerScopedAfterCapture(provider.calls, accountA)
        provider.calls.clear()
        assertTrue(failure { client.open(host.copy(localAccountId = null)) }.message.orEmpty().contains("Refresh"))
        assertTrue(provider.calls.isEmpty())
    }

    @Test
    fun discoverySkipsOnlyRetiredResourceRowsAndContinuesReading() {
        val retiredResponses = listOf(
            "not_found" to "application resource is not registered or shared",
            "permission_denied" to "resource is not owned by or currently shared with this account",
        )
        for ((code, message) in retiredResponses) {
            for (ids in listOf(listOf("retired", "healthy"), listOf("healthy", "retired"), listOf("retired"))) {
                val provider = Provider()
                ids.forEach { provider.resources.put(resource(it)) }
                provider.records["healthy"] = hostRecord()
                provider.responseOverride = { call ->
                    if (call.operation == "kv_get" && call.request.getString("resource_id") == "retired") {
                        response(JSONObject().put("code", code).put("message", message), "error")
                    } else null
                }
                val hosts = provider.client().discover()
                assertEquals(if ("healthy" in ids) listOf(host()) else emptyList<HostRecord>(), hosts)
                assertEquals(ids, provider.calls.filter { it.operation == "kv_get" }
                    .map { it.request.getString("resource_id") })
                assertOwnerScopedAfterCapture(provider.calls, accountA)
            }
        }
    }

    @Test
    fun discoveryPreservesOtherResourceFailuresAfterHealthyRows() {
        val failures = listOf(
            "not_found" to "service storage is unavailable",
            "permission_denied" to "application access is unavailable",
            "storage_error" to "application resource is not registered or shared",
            "not_found" to "resource is not owned by or currently shared with this account",
            "permission_denied" to "application resource is not registered or shared",
            "account_changed" to "Provider account changed",
        )
        for ((code, message) in failures) {
            val provider = Provider()
            listOf("healthy", "failed").forEach { provider.resources.put(resource(it)) }
            provider.records["healthy"] = hostRecord()
            provider.responseOverride = { call ->
                if (call.operation == "kv_get" && call.request.getString("resource_id") == "failed") {
                    response(JSONObject().put("code", code).put("message", message), "error")
                } else null
            }
            val rejected = failure { provider.client().discover() } as ProviderRequestFailure
            assertEquals(code, rejected.code)
            assertEquals(message, rejected.message)
            assertEquals(listOf("healthy", "failed"), provider.calls.filter { it.operation == "kv_get" }
                .map { it.request.getString("resource_id") })
        }
        val transportFailure = IOException("Provider transport unavailable")
        val provider = Provider()
        listOf("healthy", "failed").forEach { provider.resources.put(resource(it)) }
        provider.records["healthy"] = hostRecord()
        provider.responseOverride = { call ->
            if (call.operation == "kv_get" && call.request.getString("resource_id") == "failed") throw transportFailure
            null
        }
        assertSame(transportFailure, failure { provider.client().discover() })
    }

    @Test
    fun discoveryDoesNotSuppressRetirementCodesOutsideResourceReads() {
        val retiredResponses = listOf(
            "not_found" to "application resource is not registered or shared",
            "permission_denied" to "resource is not owned by or currently shared with this account",
        )
        val stages = listOf(
            "get_identity" to false,
            "register_app" to true,
            "list_devices" to true,
            "list_resources" to true,
        )
        for ((operation, scoped) in stages) {
            for ((code, message) in retiredResponses) {
                val provider = Provider()
                provider.responseOverride = { call ->
                    if (call.operation == operation && (call.account != null) == scoped) {
                        response(JSONObject().put("code", code).put("message", message), "error")
                    } else null
                }
                val rejected = failure { provider.client().discover() } as ProviderRequestFailure
                assertEquals(code, rejected.code)
                assertEquals(message, rejected.message)
                assertFalse(provider.calls.any { it.operation == "kv_get" })
            }
        }
    }

    @Test
    fun publicationTurnoverAfterTunnelAdmissionNeverWritesResourcesUnderTheNextAccount() {
        val provider = Provider()
        provider.after = { call -> if (call.operation == "register_tunnel") provider.current = ownerB }
        val failure = failure {
            provider.client().publish(PublishedService("saved-service", "Shell", "127.0.0.1", 47123),
                ownerA, ControlledHostEndpoint(47123, capability))
        }
        assertEquals("account_changed", (failure as ProviderRequestFailure).code)
        assertEquals(listOf("register_app", "register_tunnel"), provider.mutations.map { it.operation })
        assertTrue(provider.mutations.all { it.account == accountA })
        assertFalse(provider.mutations.any { it.operation == "register_resource" || it.operation == "kv_put" })
        provider.calls.forEach {
            assertEquals(accountA, it.account)
            if (it.operation == "get_identity") {
                assertEquals("request_for_account", it.method)
                assertNull(it.providerGeneration)
            } else {
                assertOwnerScoped(listOf(it), accountA)
            }
        }
    }

    @Test
    fun inactiveLegacyRecordRequiresEveryOwnerServiceResourceAndTunnelMatch() {
        val saved = SavedShell("saved-service", "User renamed shell")
        val valid = hostRecord().put("active", false).put("account_id", accountA)
            .put("device_id", deviceA).put("service_id", saved.id).put("tunnel_id", saved.id)
        val key = "hosts/$deviceA/${saved.id}"
        fun fixture(record: JSONObject = JSONObject(valid.toString())) = Provider().apply {
            resources.put(resource(key)); records[key] = record; tunnels.put(JSONObject().put("id", saved.id))
        }
        val exact = fixture()
        assertEquals(ownerA, exact.client().resolveLegacyOwner(saved))
        assertFalse(exact.mutations.any { it.operation != "register_app" })
        assertAccountScopedAfterCapture(exact.calls, accountA)
        for ((field, wrong) in listOf("account_id" to accountB, "device_id" to remoteDevice,
            "service_id" to "other-service", "tunnel_id" to "other-tunnel")) {
            val provider = fixture(JSONObject(valid.toString()).put(field, wrong))
            assertNull("Mismatched $field must not authorize migration", provider.client().resolveLegacyOwner(saved))
            assertFalse(provider.mutations.any { it.operation != "register_app" })
        }
        val missingTunnel = fixture().apply { tunnels = JSONArray() }
        assertNull(missingTunnel.client().resolveLegacyOwner(saved))
        val otherApp = fixture().apply { resources.getJSONObject(0).getJSONObject("key").put("app_id", "another.app") }
        assertNull(otherApp.client().resolveLegacyOwner(saved))
        val wrongKey = fixture().apply { resources.getJSONObject(0).getJSONObject("key").put("resource_id", "different") }
        assertNull(wrongKey.client().resolveLegacyOwner(saved))
        val malformed = fixture().apply { rawRecord = JSONArray().put(0xff) }
        assertNull(malformed.client().resolveLegacyOwner(saved))
    }

    @Test
    fun missingScopedProviderSupportNeverFallsBackAndCleanupPreservesCapturedOwner() {
        for (throwsUnknownMethod in listOf(false, true)) {
            val calls = mutableListOf<Call>()
            val unsupported = CenteralClient { method, request, expected, expectedGeneration ->
                val call = Call(method, JSONObject(request), expected, expectedGeneration); calls.add(call)
                assertNull(expectedGeneration)
                if (method == "request") response(JSONObject().put("public_key", accountA))
                else if (throwsUnknownMethod) throw IllegalArgumentException("unknown Centeral IPC method")
                else null
            }
            val rejected = failure { unsupported.captureOwner() }
            assertTrue(rejected.message.orEmpty().contains("Update Centeral"))
            if (throwsUnknownMethod) {
                assertTrue(rejected.cause is IllegalArgumentException)
                assertEquals("unknown Centeral IPC method", rejected.cause?.message)
            }
            assertEquals(listOf("request", "request_for_account"), calls.map { it.method })
            assertEquals(listOf("get_identity", "get_identity"), calls.map { it.operation })
        }
        val provider = Provider().apply { current = ownerB }
        assertEquals("account_changed", (failure { provider.client().unpublish("saved-service", ownerA) } as ProviderRequestFailure).code)
        assertTrue(provider.mutations.isEmpty())
        assertEquals(listOf(accountA), provider.calls.map { it.account })
    }

    @Test
    fun dataEofDoesNotReleaseLifetimeAndAccountTurnoverStillClosesTheExactLease() {
        val dataServer = ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).apply { soTimeout = 2_000 }
        val dataWorker = Executors.newSingleThreadExecutor()
        val dataFuture = dataWorker.submit<String> {
            dataServer.accept().use { socket ->
                socket.soTimeout = 2_000
                val input = socket.getInputStream().readBytes().decodeToString()
                socket.getOutputStream().write("complete-tail\n".encodeToByteArray())
                input
            }
        }
        val peer = LeasePeer(ready(dataPort = dataServer.localPort).toString().encodeToByteArray())
        try {
            val provider = Provider().apply { prepared = peer.prepared() }
            val client = provider.client()
            val forward = client.open(host())
            assertEquals(accountA, forward.accountId)
            assertEquals(providerGeneration, forward.providerGeneration)
            assertEquals(0, checkNotNull(forward.lifetimeLease).soTimeout)
            Socket(forward.host, forward.port).use { data ->
                data.soTimeout = 2_000
                data.getOutputStream().write("benign finite input\n".encodeToByteArray())
                data.shutdownOutput()
                assertEquals("complete-tail\n", data.getInputStream().readBytes().decodeToString())
            }
            assertEquals("benign finite input\n", dataFuture.get(3, TimeUnit.SECONDS))
            assertEquals(1L, peer.eof.count)
            assertFalse(checkNotNull(forward.lifetimeLease).isClosed)
            provider.current = ownerB
            assertEquals("account_changed", (failure { client.close(forward) } as ProviderRequestFailure).code)
            assertTrue(checkNotNull(forward.lifetimeLease).isClosed)
            peer.awaitClosed()
            val close = provider.calls.last()
            assertEquals("close_local_forward", close.operation)
            assertEquals(accountA, close.account)
            assertEquals(providerGeneration, close.providerGeneration)
            assertEquals("forward-one", close.request.getString("forward_id"))
            assertOwnerScoped(provider.calls, accountA)
        } finally {
            peer.close(); dataServer.close(); dataWorker.shutdownNow()
            assertTrue(dataWorker.awaitTermination(3, TimeUnit.SECONDS))
        }
    }

    @Test
    fun missingAdmittedForwardRemainsUnconfirmedAndClosesItsCapturedLease() {
        LeasePeer(ready().toString().encodeToByteArray()).use { peer ->
            val provider = Provider().apply { prepared = peer.prepared() }
            val client = provider.client()
            val forward = client.open(host())
            val lease = checkNotNull(forward.lifetimeLease)
            assertFalse(lease.isClosed)
            // Model a retired forward within the captured Provider instance, not account turnover.
            provider.closeFailureCode = "not_found"
            val rejected = failure { client.close(forward) }
            assertTrue(rejected is ProviderRequestFailure)
            assertEquals("not_found", (rejected as ProviderRequestFailure).code)
            assertTrue(lease.isClosed)
            peer.awaitClosed()
            val close = provider.calls.filter { it.operation == "close_local_forward" }.single()
            assertEquals("request_for_owner", close.method)
            assertEquals(accountA, close.account)
            assertEquals(providerGeneration, close.providerGeneration)
            assertEquals(forward.id, close.request.getString("forward_id"))
            assertOwnerScoped(provider.calls, accountA)
        }
    }

    @Test
    fun lifetimeConnectFailureReportsStageAndPreservesCauseAndCleanup() {
        // Reserve an owned loopback port without listening; no released-port race or probe.
        Socket().use { unavailable ->
            unavailable.bind(InetSocketAddress("127.0.0.1", 0))
            val provider = Provider().apply {
                prepared = JSONObject().put("forward_id", "forward-one").put("session_id", "session-one")
                    .put("generation", "generation-one").put("admission_timeout_ms", 2_000)
                    .put("lease", JSONObject().put("port", unavailable.localPort).put("capability", capability))
                closeFailureCode = "fixture_cleanup_unconfirmed"
            }
            val rejected = failure { provider.client().open(host()) }
            assertTrue(rejected is IOException)
            assertTrue(rejected.message.orEmpty().contains("Could not connect to Centeral's lifetime endpoint"))
            assertTrue(rejected.cause is ConnectException)
            assertTrue(rejected.message.orEmpty().contains(checkNotNull(rejected.cause?.message)))
            assertEquals(1, rejected.suppressed.size)
            assertEquals("fixture_cleanup_unconfirmed", (rejected.suppressed.single() as ProviderRequestFailure).code)
            val close = provider.calls.filter { it.operation == "close_local_forward" }.single()
            assertEquals("request_for_owner", close.method)
            assertEquals(accountA, close.account)
            assertEquals(providerGeneration, close.providerGeneration)
            assertEquals("forward-one", close.request.getString("forward_id"))
        }
    }

    @Test
    fun lifetimeAdmissionResetReportsStageAndPreservesCauseAndCleanup() {
        LeasePeer(byteArrayOf(), resetBeforeReady = true).use { peer ->
            val provider = Provider().apply { prepared = peer.prepared() }
            val rejected = failure { provider.client().open(host()) }
            peer.awaitClosed()
            assertTrue(rejected is IOException)
            assertTrue(rejected.message.orEmpty().contains("Centeral's lifetime admission failed"))
            assertFalse(rejected.message.orEmpty().contains("Could not connect"))
            assertTrue(rejected.cause is SocketException)
            assertTrue(rejected.message.orEmpty().contains(checkNotNull(rejected.cause?.message)))
            assertTrue(rejected.suppressed.isEmpty())
            val close = provider.calls.filter { it.operation == "close_local_forward" }.single()
            assertEquals("request_for_owner", close.method)
            assertEquals(accountA, close.account)
            assertEquals(providerGeneration, close.providerGeneration)
            assertEquals("forward-one", close.request.getString("forward_id"))
        }
    }

    @Test
    fun changedReadyIdentityOrRouteFailsClosedAndReleasesOnlyThePreparedForward() {
        val changes: List<(JSONObject) -> Unit> = listOf(
            { it.put("generation", "other-generation") },
            { it.getJSONObject("forward").put("id", "other-forward") },
            { it.getJSONObject("forward").put("session_id", "other-session") },
            { it.getJSONObject("forward").put("stream_control_v1", false) },
            { it.getJSONObject("forward").put("tunnel_id", "other-tunnel") },
            { it.getJSONObject("forward").getJSONObject("target").put("device_id", "other-device") },
            { it.getJSONObject("forward").getJSONObject("target").put("public_key", accountA) },
            { it.getJSONObject("forward").put("host", "192.0.2.1") },
        )
        for (change in changes) {
            val frame = ready().also(change)
            LeasePeer(frame.toString().encodeToByteArray()).use { peer ->
                val provider = Provider().apply { prepared = peer.prepared() }
                failure { provider.client().open(host()) }
                peer.awaitClosed()
                val closes = provider.calls.filter { it.operation == "close_local_forward" }
                assertEquals(1, closes.size)
                assertEquals(accountA, closes.single().account)
                assertEquals("request_for_owner", closes.single().method)
                assertEquals(providerGeneration, closes.single().providerGeneration)
                assertEquals("forward-one", closes.single().request.getString("forward_id"))
            }
        }
    }

    @Test
    fun malformedPreparationAndBoundedFailureFramesRetainExactCleanupOwnership() {
        for (field in listOf("session_id", "generation")) {
            val provider = Provider().apply {
                prepared = JSONObject().put("forward_id", "forward-one").put("session_id", "session-one")
                    .put("generation", "generation-one").also { it.remove(field) }
            }
            failure { provider.client().open(host()) }
            assertEquals("close_local_forward", provider.calls.last().operation)
            assertEquals("forward-one", provider.calls.last().request.getString("forward_id"))
            assertEquals(accountA, provider.calls.last().account)
            assertEquals("request_for_owner", provider.calls.last().method)
            assertEquals(providerGeneration, provider.calls.last().providerGeneration)
        }
        val rejected = JSONObject().put("type", "failed").put("code", "host_unavailable")
            .put("message", "The selected host is unavailable")
        LeasePeer(rejected.toString().encodeToByteArray()).use { peer ->
            val provider = Provider().apply {
                prepared = peer.prepared()
                closeFailureCode = "not_found"
            }
            val failedAdmission = failure { provider.client().open(host()) }
            assertEquals("host_unavailable", (failedAdmission as ProviderRequestFailure).code)
            assertTrue(failedAdmission.suppressed.isEmpty())
            peer.awaitClosed()
            val close = provider.calls.filter { it.operation == "close_local_forward" }.single()
            assertEquals("request_for_owner", close.method)
            assertEquals(accountA, close.account)
            assertEquals(providerGeneration, close.providerGeneration)
            assertEquals("forward-one", close.request.getString("forward_id"))
        }
        LeasePeer(byteArrayOf(), length = 16_385).use { peer ->
            val provider = Provider().apply { prepared = peer.prepared() }
            assertTrue(failure { provider.client().open(host()) }.message.orEmpty().contains("invalid lifetime response"))
            peer.awaitClosed()
            assertEquals("close_local_forward", provider.calls.last().operation)
        }
    }


    @Test
    fun runtimeRetirementUsesOneConditionalOperationWithTheCapturedOwnerAndCapability() {
        val provider = Provider()
        val client = provider.client()
        val service = PublishedService("saved-service", "Shell", "127.0.0.1", 47123)
        val publication = client.preparePublication(service, ownerA, ControlledHostEndpoint(47123, capability))
        provider.calls.clear(); provider.mutations.clear()
        provider.current = ownerB
        assertEquals("account_changed", (failure { client.retire(publication) } as ProviderRequestFailure).code)
        assertTrue(provider.mutations.isEmpty())
        assertEquals(1, provider.calls.size)
        assertEquals(accountA, provider.calls.single().account)
        provider.current = ownerA
        provider.calls.clear()
        client.retire(publication)
        assertEquals(1, provider.calls.size)
        assertEquals(1, provider.mutations.size)
        val call = provider.calls.single()
        assertEquals("request_for_account", call.method)
        assertNull(call.providerGeneration)
        assertEquals("remove_controlled_tunnel", call.operation)
        assertEquals(accountA, call.account)
        assertEquals(service.id, call.request.getString("tunnel_id"))
        assertEquals(capability, call.request.getString("control_capability"))
        val retirement = call.request.getJSONObject("retirement")
        assertEquals("hosts/$deviceA/${service.id}", retirement.getString("resource_id"))
        assertEquals("service", retirement.getString("key"))
        val bytes = retirement.getJSONArray("value")
        val record = JSONObject(ByteArray(bytes.length()) { bytes.getInt(it).toByte() }.decodeToString())
        assertFalse(record.getBoolean("active"))
        assertEquals(service.id, record.getString("service_id"))
        assertEquals(service.id, record.getString("tunnel_id"))
        assertEquals(accountA, record.getString("account_id"))
        assertEquals(deviceA, record.getString("device_id"))
        assertEquals("Shell", record.getString("name"))
    }

    @Test
    fun providerRestartRestoresTheSameEndpointOnceAndStableProbesDoNotMutate() {
        val provider = Provider()
        val client = provider.client()
        val endpoint = ControlledHostEndpoint(47123, capability)
        val publication = client.preparePublication(PublishedService("saved-service", "Shell", "127.0.0.1", endpoint.port), ownerA, endpoint)
        client.publish(publication)
        assertEquals(provider.generation, publication.confirmedProviderGeneration)
        provider.calls.clear(); provider.mutations.clear()
        client.reconcile(publication)
        assertEquals(listOf("get_identity", "list_devices"), provider.calls.map { it.operation })
        assertTrue(provider.mutations.isEmpty())
        provider.generation = "e".repeat(64)
        assertNull(provider.controlledEndpoint)
        client.reconcile(publication)
        assertEquals(endpoint.port to endpoint.capability, provider.controlledEndpoint)
        val registration = provider.mutations.single { it.operation == "register_tunnel" }
        assertEquals(endpoint.port, registration.request.getInt("port"))
        assertEquals(endpoint.capability, registration.request.getString("control_capability"))
        assertSame(endpoint, publication.endpoint)
        assertEquals(provider.generation, publication.confirmedProviderGeneration)
        provider.calls.clear(); provider.mutations.clear()
        client.reconcile(publication)
        assertTrue(provider.mutations.isEmpty())
        assertEquals(listOf("get_identity", "list_devices"), provider.calls.map { it.operation })
    }

    @Test
    fun mixedGenerationPublicationStaysUnconfirmedAndRetriesWithoutChangingItsEndpoint() {
        val provider = Provider()
        val client = provider.client()
        val publication = client.preparePublication(PublishedService("saved-service", "Shell", "127.0.0.1", 47123),
            ownerA, ControlledHostEndpoint(47123, capability))
        provider.after = { if (it.operation == "register_tunnel") provider.generation = "e".repeat(64) }
        val rejected = failure { client.publish(publication) } as ProviderRequestFailure
        assertEquals("provider_changed", rejected.code)
        assertEquals("register_resource", provider.calls.last().operation)
        assertEquals(providerGeneration, provider.calls.last().providerGeneration)
        assertFalse(provider.mutations.any { it.operation == "register_resource" })
        assertNull(publication.confirmedProviderGeneration)
        assertNull(provider.controlledEndpoint)
        assertFalse(provider.mutations.any { it.operation == "kv_put" })
        provider.after = {}
        client.reconcile(publication)
        assertEquals(47123 to capability, provider.controlledEndpoint)
        assertEquals(provider.generation, publication.confirmedProviderGeneration)
        assertTrue(provider.mutations.filter { it.operation == "register_tunnel" }
            .all { it.request.getInt("port") == 47123 && it.request.getString("control_capability") == capability })
    }

    @Test
    fun legacyUnpublishCannotRemoveTunnelOnAReplacementProvider() {
        val provider = Provider()
        provider.tunnels.put(JSONObject().put("id", "saved-service"))
        provider.after = { call ->
            if (call.operation == "list_tunnels") provider.generation = "e".repeat(64)
        }

        val rejected = failure { provider.client().unpublish("saved-service", ownerA) } as ProviderRequestFailure

        assertEquals("provider_changed", rejected.code)
        val removal = provider.calls.last()
        assertEquals("remove_tunnel", removal.operation)
        assertOwnerScoped(listOf(removal), accountA)
        assertEquals(listOf("register_app"), provider.mutations.map { it.operation })
    }

    @Test
    fun absentMalformedOrStaleGenerationNeverBlindlyPublishes() {
        for (generation in listOf(null, "", "not-a-generation", "A".repeat(64))) {
            val provider = Provider()
            val client = provider.client()
            val publication = client.preparePublication(PublishedService("saved-service", "Shell", "127.0.0.1", 47123),
                ownerA, ControlledHostEndpoint(47123, capability))
            provider.generation = generation
            assertTrue(failure { client.publish(publication) }.message.orEmpty().contains("Update Centeral"))
            assertTrue(provider.mutations.isEmpty())
            assertNull(provider.controlledEndpoint)
            repeat(2) {
                assertTrue(failure { client.reconcile(publication) }.message.orEmpty().contains("Update Centeral"))
                assertNull(publication.confirmedProviderGeneration)
                assertTrue(provider.mutations.isEmpty())
            }
        }
        val provider = Provider()
        val client = provider.client()
        val publication = client.preparePublication(PublishedService("saved-service", "Shell", "127.0.0.1", 47123),
            ownerA, ControlledHostEndpoint(47123, capability))
        client.publish(publication)
        provider.mutations.clear()
        provider.current = ownerB
        assertEquals("account_changed", (failure { client.reconcile(publication) } as ProviderRequestFailure).code)
        assertTrue(provider.mutations.isEmpty())
        provider.current = ownerA
        failure { client.reconcile(publication) { false } }
        assertTrue(provider.mutations.isEmpty())
    }

    private data class Call(
        val method: String,
        val request: JSONObject,
        val account: String?,
        val providerGeneration: String?,
    ) {
        val operation: String get() = request.getString("operation")
    }

    private class Provider {
        var current = ownerA
        var controlledEndpoint: Pair<Int, String>? = null
        var generation: String? = providerGeneration
            set(value) {
                if (field != value) controlledEndpoint = null
                field = value
            }
        val calls = mutableListOf<Call>()
        val mutations = mutableListOf<Call>()
        var after: (Call) -> Unit = {}
        var responseOverride: (Call) -> String? = { null }
        var resources = JSONArray()
        val records = mutableMapOf<String, JSONObject>()
        var rawRecord: JSONArray? = null
        var tunnels = JSONArray()
        var prepared = JSONObject()
        var closeFailureCode: String? = null
        fun client() = CenteralClient { method, json, expected, expectedGeneration ->
            val call = Call(method, JSONObject(json), expected, expectedGeneration)
            calls.add(call)
            when (method) {
                "request" -> check(call.operation == "get_identity" && expected == null && expectedGeneration == null)
                "request_for_account" -> check(expected != null && expectedGeneration == null)
                "request_for_owner" -> {
                    check(expected != null && expectedGeneration != null)
                    if (expectedGeneration != generation) return@CenteralClient response(
                        JSONObject().put("code", "provider_changed").put("message", "Provider instance changed"), "error")
                }
                else -> error("Unexpected Provider method: $method")
            }
            if (expected != null && expected != current.accountId) return@CenteralClient response(
                JSONObject().put("code", "account_changed").put("message", "Provider account changed"), "error")
            responseOverride(call)?.let { return@CenteralClient it }
            if (call.operation == "close_local_forward" && closeFailureCode != null) {
                return@CenteralClient JSONObject().put("result", "error")
                    .put("data", JSONObject().put("code", closeFailureCode)
                        .put("message", "Forward not found; remote cleanup is unconfirmed")).toString()
            }
            val data: Any = when (call.operation) {
                "get_identity" -> JSONObject().put("public_key", current.accountId)
                "list_devices" -> JSONArray().put(JSONObject().put("id", current.deviceId).put("name", "Owned phone").put("current", true))
                "list_resources" -> resources
                "list_tunnels" -> tunnels
                "kv_get" -> rawRecord ?: records[call.request.getString("resource_id")]?.let(::bytes) ?: JSONObject.NULL
                "get_stream_control_version" -> JSONObject().put("version", 1)
                "prepare_controlled_local_forward" -> prepared
                "register_tunnel" -> {
                    mutations.add(call)
                    controlledEndpoint = call.request.getInt("port") to call.request.getString("control_capability")
                    JSONObject().put("endpoint_protocol", "controlled_stream_v1")
                }
                "register_app", "register_resource", "kv_put", "remove_tunnel", "remove_controlled_tunnel", "close_local_forward" -> {
                    mutations.add(call); JSONObject()
                }
                else -> error("Unexpected operation ${call.operation}")
            }
            val result = if (call.operation == "get_stream_control_version") "stream_control_version" else "ok"
            val response = JSONObject(response(data, result)).apply {
                generation?.let { put("provider_generation", it) }
            }.toString()
            after(call)
            response
        }
    }

    private class LeasePeer(
        private val frame: ByteArray,
        private val length: Int = frame.size,
        private val resetBeforeReady: Boolean = false,
    ) : AutoCloseable {
        private val server = ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).apply { soTimeout = 2_000 }
        private val accepted = AtomicReference<Socket?>()
        private val worker = Executors.newSingleThreadExecutor()
        val eof = CountDownLatch(1)
        private val result = worker.submit<Unit> {
            server.accept().use { socket ->
                accepted.set(socket); socket.soTimeout = 3_000
                val auth = ByteArray(32)
                DataInputStream(socket.getInputStream()).readFully(auth)
                assertArrayEquals(ByteArray(32) { 0xcc.toByte() }, auth)
                if (resetBeforeReady) {
                    socket.setSoLinger(true, 0)
                    socket.close()
                    eof.countDown()
                    return@submit
                }
                val output = DataOutputStream(socket.getOutputStream())
                output.writeInt(length); output.write(frame); output.flush()
                assertEquals(-1, socket.getInputStream().read())
                eof.countDown()
            }
        }
        fun prepared() = JSONObject().put("forward_id", "forward-one").put("session_id", "session-one")
            .put("generation", "generation-one").put("admission_timeout_ms", 2_000)
            .put("lease", JSONObject().put("port", server.localPort).put("capability", capability))
        fun awaitClosed() { result.get(4, TimeUnit.SECONDS); assertEquals(0L, eof.count) }
        override fun close() {
            accepted.get()?.close(); server.close(); worker.shutdownNow()
            assertTrue(worker.awaitTermination(3, TimeUnit.SECONDS))
        }
    }

    private fun assertAccountScopedAfterCapture(calls: List<Call>, account: String) {
        assertEquals("request", calls.first().method)
        assertEquals("get_identity", calls.first().operation)
        assertNull(calls.first().account)
        assertTrue(calls.all { it.providerGeneration == null })
        assertTrue(calls.drop(1).all { it.method == "request_for_account" && it.account == account })
    }
    private fun assertOwnerScopedAfterCapture(calls: List<Call>, account: String) {
        assertEquals("request", calls.first().method)
        assertEquals("get_identity", calls.first().operation)
        assertNull(calls.first().account)
        assertNull(calls.first().providerGeneration)
        assertOwnerScoped(calls.drop(1), account)
    }
    private fun assertOwnerScoped(calls: List<Call>, account: String) {
        assertTrue(calls.isNotEmpty())
        assertTrue(calls.all {
            it.method == "request_for_owner" && it.account == account && it.providerGeneration == providerGeneration
        })
    }
    private fun failure(action: () -> Unit): Exception {
        try { action() } catch (failure: Exception) { return failure }
        error("Expected the operation to fail")
    }
    companion object {
        private val accountA = "a".repeat(64)
        private val accountB = "b".repeat(64)
        private val deviceA = "1".repeat(64)
        private val remoteDevice = "2".repeat(64)
        private val providerGeneration = "d".repeat(64)
        private val ownerA = ShellOwner(accountA, deviceA)
        private val ownerB = ShellOwner(accountB, "3".repeat(64))
        private val capability = "c".repeat(64)
        private fun response(data: Any, result: String = "ok") = JSONObject().put("result", result).put("data", data).toString()
        private fun bytes(value: JSONObject) = JSONArray().apply { value.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) } }
        private fun resource(id: String) = JSONObject().put("kind", "key_value")
            .put("key", JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", id))
        private fun hostRecord() = JSONObject().put("active", true).put("service_id", "remote-service").put("name", "Remote shell")
            .put("account_id", accountB).put("device_id", remoteDevice).put("device_name", "Remote device").put("tunnel_id", "remote-tunnel")
        private fun host() = HostRecord("remote-service", "Remote shell", accountB, remoteDevice,
            "Remote device", "remote-tunnel", accountA, providerGeneration = providerGeneration)
        private fun ready(dataPort: Int = 47124) = JSONObject().put("type", "ready").put("generation", "generation-one")
            .put("forward", JSONObject().put("id", "forward-one").put("session_id", "session-one")
                .put("stream_control_v1", true).put("host", "127.0.0.1").put("port", dataPort)
                .put("tunnel_id", "remote-tunnel").put("target", CenteralClient.forwardTarget(host(), accountA)))
    }
}
