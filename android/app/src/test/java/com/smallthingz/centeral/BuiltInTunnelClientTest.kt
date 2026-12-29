package com.smallthingz.centeral

import androidx.lifecycle.ViewModelStore
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.RuntimeEnvironment
import java.util.concurrent.AbstractExecutorService
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class BuiltInTunnelClientTest {
    private val account = "a".repeat(64)
    private val remoteAccount = "b".repeat(64)
    private val appId = "com.smallthingz.centeral.tunnels.qa"
    private fun remote(transport: String = "tcp") = TunnelDescriptor(remoteAccount, "desktop_2-opaque",
        "c".repeat(32), "d".repeat(32), "Development service", transport, true)
    private fun bytes(descriptor: TunnelDescriptor) = JSONArray().apply {
        descriptor.json().toString().encodeToByteArray().forEach { put(it.toInt() and 255) }
    }

    private class Journal : BuiltInTunnelJournal {
        val stored = linkedMapOf<String, TunnelCleanup>()
        private fun key(record: TunnelCleanup) = record.descriptor?.tunnelId ?: record.forward!!.id
        override fun records(accountId: String) = stored.values.toList()
        override fun remember(accountId: String, record: TunnelCleanup) { stored[key(record)] = record }
        override fun forget(accountId: String, record: TunnelCleanup) { stored.remove(key(record)) }
    }

    private inner class Provider : BuiltInTunnelRequest {
        var generation = "1".repeat(64)
        var generationOnOpen: String? = null
        var onOpen: () -> Unit = {}
        var failActiveWrite = false
        var failInactiveWrite = false
        var failShare = false
        var denyUnshare = false
        var failNextListResources = false
        val tunnels = linkedMapOf<String, JSONObject>()
        val resources = linkedMapOf<String, JSONObject>()
        val values = linkedMapOf<String, TunnelDescriptor>()
        val shared = linkedSetOf<String>()
        val forwards = linkedSetOf<String>()
        val closedForwards = mutableListOf<String>()
        val events = mutableListOf<JSONObject>()
        val operations = mutableListOf<String>()
        private var registeredProtocols: Set<String> = emptySet()

        fun requireUdpRegistration() {
            check("centeral.tunnel.udp" in registeredProtocols) { "UDP admission requires the actual app protocol declaration" }
        }

        fun add(descriptor: TunnelDescriptor) {
            values[descriptor.resourceId] = descriptor
            resources[descriptor.resourceId] = JSONObject().put("key",
                JSONObject().put("app_id", appId).put("resource_id", descriptor.resourceId))
                .put("kind", "key_value").put("metadata", JSONObject().put("kind", "centeral.tunnel").put("schema", "1"))
        }
        private fun reply(result: String, data: Any? = null) = JSONObject().put("result", result)
            .put("provider_generation", generation).apply { if (data != null) put("data", data) }.toString()
        private fun failure(code: String, text: String) = JSONObject().put("result", "error")
            .put("data", JSONObject().put("code", code).put("message", text)).toString()
        private fun group() = JSONObject().put("id", "group-1").put("name", "Team")
            .put("members", JSONArray().put(JSONObject().put("public_key", account).put("role", "admin")))
            .put("resources", JSONArray().apply {
                shared.forEach { put(JSONObject().put("app_id", appId).put("resource_id", it)) }
            })
        fun event(status: String) {
            events += JSONObject().put("sequence", events.size + 1).put("event",
                JSONObject().put("type", "session_changed").put("id", "session-1").put("status", status))
        }

        override fun send(binding: BuiltInTunnelBinding, requestJson: String): String {
            assertEquals(account, binding.accountId)
            val request = JSONObject(requestJson)
            val operation = request.getString("operation")
            operations += operation
            return when (operation) {
                "get_identity" -> reply("identity", JSONObject().put("public_key", account))
                "register_app" -> {
                    val protocols = request.getJSONArray("protocols")
                    registeredProtocols = (0 until protocols.length()).map { protocols.getString(it) }.toSet()
                    reply("app", JSONObject().put("id", appId))
                }
                "list_devices" -> reply("devices", JSONArray().put(
                    JSONObject().put("id", "phone_1-opaque").put("current", true).put("name", "Phone")))
                "list_resources" -> if (failNextListResources) {
                    failNextListResources = false
                    failure("storage", "reload failed")
                } else reply("resources", JSONArray(resources.values.toList()))
                "list_tunnels" -> reply("tunnels", JSONArray(tunnels.values.toList()))
                "list_groups" -> reply("groups", JSONArray().put(group()))
                "kv_get_snapshot_range" -> {
                    val descriptor = values[request.getString("resource_id")]
                    if (descriptor == null) failure("not_found", "missing")
                    else reply("value_range", JSONObject().put("value", bytes(descriptor))
                        .put("total_size", descriptor.json().toString().encodeToByteArray().size))
                }
                "register_tunnel" -> {
                    val id = request.getString("id")
                    val record = JSONObject(request.toString()).put("owner_app", appId).put("allowed", JSONArray())
                    tunnels[id] = record
                    reply("tunnel", record)
                }
                "register_resource" -> {
                    val id = request.getString("id")
                    val resource = JSONObject().put("key", JSONObject().put("app_id", appId).put("resource_id", id))
                        .put("kind", request.getString("kind")).put("metadata", request.getJSONObject("metadata"))
                    resources[id] = resource
                    reply("resource", resource)
                }
                "kv_put" -> {
                    val id = request.getString("resource_id")
                    val value = TunnelDescriptor.parse(id, request.getJSONArray("value"))!!
                    when {
                        value.active && failActiveWrite -> { failActiveWrite = false; failure("storage", "write failed") }
                        !value.active && failInactiveWrite -> { failInactiveWrite = false; failure("storage", "retirement failed") }
                        id !in resources -> failure("not_found", "missing")
                        else -> { values[id] = value; reply("applied") }
                    }
                }
                "remove_tunnel" -> {
                    if (tunnels.remove(request.getString("tunnel_id")) == null) failure("not_found", "already absent")
                    else reply("applied")
                }
                "set_tunnel_access" -> {
                    val tunnel = tunnels.getValue(request.getString("tunnel_id"))
                    tunnel.put("allowed", if (request.getBoolean("allowed")) JSONArray().put(request.getJSONObject("target")) else JSONArray())
                    reply("applied")
                }
                "share_resource" -> {
                    if (failShare) { failShare = false; failure("storage", "share failed") }
                    else { shared += request.getString("resource_id"); reply("applied") }
                }
                "unshare_resource" -> {
                    if (denyUnshare) failure("permission_denied", "admin role changed")
                    else { shared -= request.getString("resource_id"); reply("applied") }
                }
                "poll_events" -> reply("events", JSONArray(events.filter { it.getLong("sequence") > request.getLong("after_sequence") }))
                "open_local_tcp_forward" -> {
                    forwards += "forward-1"
                    generationOnOpen?.let { generation = it }
                    onOpen()
                    reply("local_forward", JSONObject().put("id", "forward-1").put("session_id", "session-1")
                        .put("host", "127.0.0.1").put("port", 34567))
                }
                "close_local_forward" -> {
                    val id = request.getString("forward_id")
                    closedForwards += id
                    if (!forwards.remove(id)) failure("not_found", "already closed") else reply("applied")
                }
                else -> error("Unexpected operation: $operation")
            }
        }
    }

    private fun client(provider: Provider, journal: Journal, current: () -> Boolean = { true }) =
        BuiltInTunnelClient(appId, BuiltInTunnelBinding(account, 7), provider, journal, current)

    @Test fun descriptorAcceptsOpaqueDeviceAndRejectsPathMismatchAndOversizeName() {
        val descriptor = remote()
        assertEquals(descriptor, TunnelDescriptor.parse(descriptor.resourceId, bytes(descriptor)))
        val scalarName = descriptor.copy(name = "e".repeat(230) + "\uD83D\uDE00".repeat(6))
        assertEquals(254, scalarName.name.encodeToByteArray().size)
        assertEquals(236, scalarName.name.codePointCount(0, scalarName.name.length))
        assertEquals(scalarName, TunnelDescriptor.parse(scalarName.resourceId, bytes(scalarName)))
        assertNull(TunnelDescriptor.parse("tunnels/other/" + descriptor.serviceId, bytes(descriptor)))
        assertNull(TunnelDescriptor.parse(descriptor.resourceId, bytes(descriptor.copy(name = "e".repeat(241)))))
        assertNull(TunnelDescriptor.parse(descriptor.resourceId, bytes(descriptor.copy(name = "\u00e9".repeat(129)))))
    }

    @Test fun generationlessErrorRetainsCodeAndMissingCleanupIsIdempotent() {
        val provider = Provider()
        val journal = Journal()
        val record = TunnelCleanup(descriptor = remote().copy(accountId = account, deviceId = "phone_1-opaque"))
        journal.remember(account, record)
        client(provider, journal).recover()
        assertTrue(journal.stored.isEmpty())
        assertTrue(provider.operations.contains("remove_tunnel"))
    }

    @Test fun supplementaryUnicodeNamePublishesAndRoundTripsAcrossCatalog() {
        val provider = Provider()
        val journal = Journal()
        val client = client(provider, journal)
        val name = "e".repeat(230) + "\uD83D\uDE00".repeat(6)
        client.publish(name, "127.0.0.1", 8080, "tcp")
        assertEquals(name, client.load().local.single().name)
        assertEquals(name, provider.values.values.single().name)
        client.closeOwned()
        assertTrue(provider.tunnels.isEmpty())
        assertTrue(journal.stored.isEmpty())
    }

    @Test fun partialPublishRetiresExactCreatedTunnelAndPreservesOriginalFailure() {
        val provider = Provider().apply { failActiveWrite = true }
        val journal = Journal()
        val failure = runCatching { client(provider, journal).publish("Local server", "127.0.0.1", 8080, "tcp") }.exceptionOrNull()
        assertTrue(failure is BuiltInTunnelFailure)
        assertEquals("storage", (failure as BuiltInTunnelFailure).code)
        assertTrue(provider.tunnels.isEmpty())
        assertTrue(provider.values.values.single().active.not())
        assertTrue(journal.stored.isEmpty())
    }

    @Test fun inactiveWriteFailureRemainsRetryableAfterActualTunnelRemoval() {
        val provider = Provider()
        val journal = Journal()
        val client = client(provider, journal)
        client.publish("Local server", "127.0.0.1", 8080, "tcp")
        val local = client.load().local.single()
        provider.failInactiveWrite = true
        assertTrue(runCatching { client.remove(local) }.isFailure)
        assertTrue(provider.tunnels.isEmpty())
        assertEquals(1, journal.stored.size)
        client.recover()
        assertTrue(journal.stored.isEmpty())
        assertFalse(provider.values.getValue(local.descriptor!!.resourceId).active)
    }

    @Test fun partialShareShowsBothStatesAndCanRetrySameDesiredGrant() {
        val provider = Provider()
        val journal = Journal()
        val client = client(provider, journal)
        client.publish("Local server", "127.0.0.1", 8080, "tcp")
        val before = client.load()
        provider.failShare = true
        assertTrue(runCatching { client.setGroup(before.local.single(), before.groups.single(), true) }.isFailure)
        val partial = client.load()
        assertEquals(setOf("group-1"), partial.local.single().allowedGroups)
        assertTrue(partial.local.single().sharedGroups.isEmpty())
        client.setGroup(partial.local.single(), partial.groups.single(), true)
        val complete = client.load().local.single()
        assertEquals(complete.allowedGroups, complete.sharedGroups)
    }

    @Test fun changedProviderGenerationAfterForwardCreationClosesExactReturnedIdentity() {
        val provider = Provider().apply { add(remote()); generationOnOpen = "2".repeat(64) }
        val journal = Journal()
        val client = client(provider, journal)
        client.load()
        assertTrue(runCatching { client.open(remote()) }.isFailure)
        assertEquals(listOf("forward-1"), provider.closedForwards)
        assertTrue(provider.forwards.isEmpty())
        assertTrue(journal.stored.isEmpty())
    }

    @Test fun staleAccountEpochAfterForwardCreationClosesExactReturnedIdentity() {
        var current = true
        val provider = Provider().apply { add(remote()); onOpen = { current = false } }
        val journal = Journal()
        assertTrue(runCatching { client(provider, journal) { current }.open(remote()) }.isFailure)
        assertEquals(listOf("forward-1"), provider.closedForwards)
        assertTrue(journal.stored.isEmpty())
    }

    @Test fun sessionEventsDistinguishRequestedOpenRejectedAndClosedWithoutReopening() {
        val provider = Provider().apply { add(remote()) }
        val journal = Journal()
        val client = client(provider, journal)
        var forward = client.open(remote())
        assertEquals("requested", forward.status)
        provider.event("open")
        forward = client.poll(listOf(forward)).single()
        assertEquals("open", forward.status)
        provider.event("rejected")
        forward = client.poll(listOf(forward)).single()
        assertEquals("rejected", forward.status)
        provider.event("closed")
        assertEquals("closed", client.poll(listOf(forward)).single().status)
        assertEquals(1, provider.operations.count { it == "open_local_tcp_forward" })
    }

    @Test fun staleEpochDeniedCleanupKeepsExactDebtForNextAdmittedAccountSession() {
        var current = true
        val provider = Provider().apply { add(remote()); onOpen = { current = false } }
        val journal = Journal()
        val guarded = BuiltInTunnelRequest { binding, json ->
            check(current) { "The account session changed." }
            provider.send(binding, json)
        }
        val old = BuiltInTunnelClient(appId, BuiltInTunnelBinding(account, 7), guarded, journal) { current }
        val failure = runCatching { old.open(remote()) }.exceptionOrNull()!!
        assertTrue(failure.suppressed.isNotEmpty())
        assertEquals("forward-1", journal.stored.values.single().forward!!.id)
        assertEquals(setOf("forward-1"), provider.forwards)
        current = true
        BuiltInTunnelClient(appId, BuiltInTunnelBinding(account, 8), guarded, journal) { current }.recover()
        assertTrue(journal.stored.isEmpty())
        assertTrue(provider.forwards.isEmpty())
    }

    @Test fun udpNeverCreatesTcpForward() {
        val provider = Provider().apply { add(remote("udp")) }
        val journal = Journal()
        assertTrue(runCatching { client(provider, journal).open(remote("udp")) }.isFailure)
        assertFalse(provider.operations.contains("open_local_tcp_forward"))
    }

    @Test fun explicitRefreshCanRecoverNewProviderWithoutRetainingOldPublication() {
        val provider = Provider()
        val journal = Journal()
        val client = client(provider, journal)
        client.publish("Local server", "127.0.0.1", 8080, "tcp")
        provider.generation = "2".repeat(64)
        assertTrue(runCatching { client.load() }.isFailure)
        client.refreshSession()
        assertTrue(client.load().local.isEmpty())
        assertTrue(journal.stored.isEmpty())
    }

    @Test fun lostAdminClosesAccessAndReportsRetainedInactiveShareWithoutBlockingRecovery() {
        val provider = Provider()
        val journal = Journal()
        val client = client(provider, journal)
        client.publish("Local server", "127.0.0.1", 8080, "tcp")
        val catalog = client.load()
        client.setGroup(catalog.local.single(), catalog.groups.single(), true)
        provider.denyUnshare = true
        client.remove(client.load().local.single())
        assertTrue(provider.tunnels.isEmpty())
        assertFalse(provider.values.values.single().active)
        assertTrue(provider.shared.isNotEmpty())
        assertTrue(client.takeWarnings().single().contains("inactive catalog"))
        assertTrue(journal.stored.isEmpty())
        client.recover()
    }

    private class QueuedWorker : AbstractExecutorService() {
        private val tasks = ArrayDeque<Runnable>()
        private var stopped = false
        override fun execute(command: Runnable) { check(!stopped); tasks.addLast(command) }
        fun drain() { while (tasks.isNotEmpty()) tasks.removeFirst().run() }
        override fun shutdown() { stopped = true }
        override fun shutdownNow(): MutableList<Runnable> = tasks.toMutableList().also { tasks.clear(); stopped = true }
        override fun isShutdown() = stopped
        override fun isTerminated() = stopped && tasks.isEmpty()
        override fun awaitTermination(timeout: Long, unit: TimeUnit) = isTerminated
    }

    @Test fun ambiguousPersistentAdmissionDoesNotReopenOrInventAnEndpoint() {
        val provider = Provider().apply { add(remote()) }
        val worker = QueuedWorker()
        val application = RuntimeEnvironment.getApplication()
        application.getSharedPreferences("builtin_tunnel_cleanup_v1", android.content.Context.MODE_PRIVATE)
            .edit().clear().commit()
        application.getSharedPreferences("builtin_persistent_tunnel_operations_v1", android.content.Context.MODE_PRIVATE)
            .edit().clear().commit()
        var opens = 0
        val failing = BuiltInTunnelRequest { binding, json ->
            when (JSONObject(json).getString("operation")) {
                "open_persistent_tcp_forward_operation" -> {
                    opens++
                    assertEquals(provider.generation, binding.providerGeneration)
                    JSONObject().put("result", "error").put("data",
                        JSONObject().put("code", "network").put("message", "reply lost")).toString()
                }
                "get_persistent_tcp_forward_operation" -> JSONObject().put("result", "persistent_forward_operation")
                    .put("provider_generation", provider.generation).put("data", JSONObject.NULL).toString()
                "close_persistent_tcp_forward_operation" -> error("Fixture cleanup remains unresolved")
                else -> provider.send(binding, json)
            }
        }
        val model = BuiltInTunnelModel(application, appId, failing, worker) { action -> action() }
        val store = ViewModelStore().apply { put("tunnels", model) }
        try {
            model.bind(BuiltInTunnelBinding(account, 7))
            worker.drain()
            model.open(remote())
            worker.drain()
            assertNotNull(model.state.error)
            assertEquals(1, opens)
            assertTrue(model.state.forwards.isEmpty())
            assertEquals("unknown", model.state.persistentForwards.single().phase)
            assertNull(model.state.persistentForwards.single().host)
            assertFalse(model.state.busy)
            model.refresh()
            worker.drain()
            model.open(remote())
            worker.drain()
            assertEquals(1, opens)
            assertTrue(model.state.forwards.isEmpty())
            assertNull(model.state.persistentForwards.single().host)
        } finally {
            store.clear()
            worker.drain()
        }
        assertTrue(worker.isTerminated)
    }

    @Test fun udpStopNoticeRequiresCleanupAndFailedRetryClearsEarlierSuccess() {
        val first = remote("udp")
        val second = first.copy(serviceId = "e".repeat(32), tunnelId = "f".repeat(32), name = "Second UDP service")
        val provider = Provider().apply { add(first); add(second) }
        val records = linkedMapOf<Long, JSONObject>()
        val worker = QueuedWorker()
        val application = RuntimeEnvironment.getApplication()
        application.getSharedPreferences("builtin_tunnel_cleanup_v1", android.content.Context.MODE_PRIVATE).edit().clear().commit()
        application.getSharedPreferences("builtin_persistent_tunnel_operations_v1", android.content.Context.MODE_PRIVATE).edit().clear().commit()
        var failClose = false
        var opens = 0
        val closes = mutableListOf<Long>()
        val forwarding = BuiltInTunnelRequest { binding, json ->
            val request = JSONObject(json)
            val operation = request.getString("operation")
            if (operation !in setOf("open_persistent_forward_operation", "get_persistent_forward_operation",
                    "close_persistent_forward_operation", "retire_persistent_forward_operations_through")) {
                provider.send(binding, json)
            } else {
                provider.operations += operation
                assertEquals(account, binding.accountId)
                assertEquals(provider.generation, binding.providerGeneration)
                assertEquals(account, request.getString("expected_account"))
                val data: Any = if (operation == "retire_persistent_forward_operations_through") JSONObject.NULL else {
                    assertEquals("udp", request.getString("transport"))
                    val id = request.getJSONObject("operation_id")
                    val sequence = id.getLong("sequence")
                    when (operation) {
                        "open_persistent_forward_operation" -> {
                            provider.requireUdpRegistration()
                            opens++
                            val target = request.getJSONObject("target")
                            val tunnel = request.getString("tunnel_id")
                            val forward = JSONObject().put("id", "udp-$sequence").put("target", target).put("tunnel_id", tunnel)
                                .put("host", "127.0.0.1").put("port", 34567 + sequence.toInt()).put("state", "listening")
                                .put("active_connections", 0).put("accepted_connections", 0).put("pending_cleanup_connections", 0)
                                .put("untracked_cleanup_connections", 0).put("last_error", JSONObject.NULL)
                            JSONObject().put("operation_id", id).put("account_public_key", account).put("provider_instance", "fixture-udp-provider")
                                .put("provider_current", true).put("transport", "udp").put("phase", "open")
                                .put("request", JSONObject().put("target", target).put("tunnel_id", tunnel).put("local_port", 0))
                                .put("forward", forward).put("close", JSONObject.NULL).put("udp_close", JSONObject.NULL)
                                .put("error", JSONObject.NULL).also { records[sequence] = it }
                        }
                        "get_persistent_forward_operation" -> records.getValue(sequence)
                        else -> {
                            closes += sequence
                            check(!failClose) { "Fixture UDP close is unresolved" }
                            records.getValue(sequence).apply {
                                val forward = getJSONObject("forward")
                                forward.put("state", "closed")
                                put("phase", "closed").put("udp_close", JSONObject()
                                    .put("forward_id", forward.getString("id")).put("local_listener_joined", true)
                                    .put("local_workers_joined", true).put("local_session_closes_accepted", true)
                                    .put("remote_socket_join", "not_observed").put("pending_associations", JSONArray())
                                    .put("untracked_cleanup_associations", 0).put("rejected_admissions", 0).put("last_error", JSONObject.NULL))
                            }
                        }
                    }
                }
                JSONObject().put("result", if (operation == "retire_persistent_forward_operations_through") "applied" else "forward_operation")
                    .put("provider_generation", provider.generation).put("data", data).toString()
            }
        }
        val model = BuiltInTunnelModel(application, appId, forwarding, worker) { it() }
        val store = ViewModelStore().apply { put("tunnels", model) }
        try {
            model.bind(BuiltInTunnelBinding(account, 7)); worker.drain()
            model.open(first); worker.drain()
            model.open(second); worker.drain()
            assertNull(model.state.error)
            assertEquals(2, model.state.persistentForwards.size)
            val firstView = model.state.persistentForwards.single { it.name == first.name }
            val secondView = model.state.persistentForwards.single { it.name == second.name }
            assertEquals("udp", firstView.transport)
            model.closePersistent(firstView); worker.drain()
            assertNull(model.state.error)
            assertEquals("UDP port stopped.", model.state.notice)
            failClose = true
            model.closePersistent(secondView)
            assertNull(model.state.notice) // Cleared before the queued Close can fail.
            worker.drain()
            assertNotNull(model.state.error)
            assertNull(model.state.notice)
            assertEquals(secondView.id, model.state.persistentForwards.single().id)
            failClose = false
            model.closePersistent(model.state.persistentForwards.single()); worker.drain()
            assertNull(model.state.error)
            assertTrue(model.state.persistentForwards.isEmpty())
            assertEquals(2, opens)
            assertEquals(listOf(1L, 2L, 2L), closes)
            assertFalse(provider.operations.contains("open_local_tcp_forward"))
            assertFalse(provider.operations.contains("open_persistent_tcp_forward_operation"))
        } finally {
            failClose = false
            store.clear(); worker.drain()
        }
        assertTrue(worker.isTerminated)
    }

    @Test fun persistentCleanupFailureStillClosesLegacyForwardAndPublication() {
        val provider = Provider().apply { add(remote()) }
        val application = RuntimeEnvironment.getApplication()
        val preferences = "persistent-mixed-cleanup-fixture"
        application.getSharedPreferences(preferences, android.content.Context.MODE_PRIVATE).edit().clear().commit()
        val transport = BuiltInTunnelRequest { binding, json ->
            when (JSONObject(json).getString("operation")) {
                "open_persistent_tcp_forward_operation" -> error("Uncertain persistent admission")
                "get_persistent_tcp_forward_operation" -> JSONObject().put("result", "persistent_forward_operation")
                    .put("provider_generation", provider.generation).put("data", JSONObject.NULL).toString()
                "close_persistent_tcp_forward_operation" -> error("Persistent cleanup still pending")
                else -> provider.send(binding, json)
            }
        }
        val journal = Journal()
        val client = BuiltInTunnelClient(appId, BuiltInTunnelBinding(account, 7), transport, journal) { true }
        client.enablePersistent(PreferencesPersistentTunnelJournal(application, appId, preferences))
        client.refreshSession()
        client.publish("Local service", "127.0.0.1", 8080, "tcp")
        client.open(remote())
        assertTrue(runCatching { client.openPersistent(remote()) }.isFailure)
        assertTrue(runCatching { client.closeOwned() }.isFailure)
        assertEquals(listOf("forward-1"), provider.closedForwards)
        assertTrue(provider.tunnels.isEmpty())
        assertTrue(journal.stored.isEmpty())
        assertEquals(1, client.persistentForwards().size)
    }

    @Test fun replacementProviderHistoryRemainsReadableAfterOldOwnerCleanupFails() {
        val provider = Provider().apply { add(remote()) }
        val application = RuntimeEnvironment.getApplication()
        val preferences = "persistent-replacement-fixture"
        application.getSharedPreferences(preferences, android.content.Context.MODE_PRIVATE).edit().clear().commit()
        var receipt: JSONObject? = null
        var opens = 0
        var historicalGets = 0
        val originalGeneration = provider.generation
        val transport = BuiltInTunnelRequest { binding, json ->
            val request = JSONObject(json)
            val operation = request.getString("operation")
            if (operation.contains("persistent_tcp_forward")) {
                if (binding.providerGeneration != provider.generation) {
                    JSONObject().put("result", "error").put("data", JSONObject().put("code", "provider_changed")).toString()
                } else {
                    val result: Any = when (operation) {
                        "open_persistent_tcp_forward_operation" -> {
                            opens++
                            JSONObject().put("operation_id", request.getJSONObject("operation_id"))
                                .put("account_public_key", account).put("provider_instance", "original-instance").put("provider_current", true)
                                .put("request", JSONObject().put("target", request.getJSONObject("target"))
                                    .put("tunnel_id", request.getString("tunnel_id")).put("local_port", 0))
                                .put("phase", "pending").put("forward", JSONObject.NULL).put("close", JSONObject.NULL).put("error", JSONObject.NULL)
                                .also { receipt = it }
                        }
                        "get_persistent_tcp_forward_operation" -> {
                            if (provider.generation != originalGeneration) historicalGets++
                            checkNotNull(receipt)
                        }
                        "retire_persistent_tcp_forward_operations_through" -> JSONObject.NULL
                        else -> error("Unexpected operation $operation")
                    }
                    JSONObject().put("result", if (operation.startsWith("retire_")) "applied" else "persistent_forward_operation")
                        .put("data", result).put("provider_generation", provider.generation).toString()
                }
            } else provider.send(binding, json)
        }
        val client = BuiltInTunnelClient(appId, BuiltInTunnelBinding(account, 7), transport, Journal()) { true }
        client.enablePersistent(PreferencesPersistentTunnelJournal(application, appId, preferences))
        client.refreshSession()
        client.openPersistent(remote())
        checkNotNull(receipt).put("phase", "failed").put("provider_current", false)
        provider.generation = "2".repeat(64)
        client.refreshSession()
        assertEquals(1, opens)
        assertEquals(1, historicalGets)
        assertTrue(client.persistentForwards().isEmpty())
        client.closeOwned()
    }

    @Test fun publicationValidationStaysLocalAndPreservesOperationFailure() {
        val provider = Provider()
        val worker = QueuedWorker()
        val application = RuntimeEnvironment.getApplication()
        application.getSharedPreferences("builtin_tunnel_cleanup_v1", android.content.Context.MODE_PRIVATE)
            .edit().clear().commit()
        val model = BuiltInTunnelModel(application, appId, provider, worker) { action -> action() }
        val store = ViewModelStore().apply { put("tunnels", model) }
        try {
            model.bind(BuiltInTunnelBinding(account, 7))
            worker.drain()
            provider.failNextListResources = true
            model.refresh()
            worker.drain()
            val operationFailure = model.state.error
            assertTrue(operationFailure!!.contains("reload failed"))
            val beforeInvalid = model.state
            val requestsBeforeInvalid = provider.operations.toList()
            model.publish("Local server", "127.0.0.1", "0", "tcp")
            assertEquals("Enter a port between 1 and 65535.", model.state.publicationValidationError)
            assertEquals(beforeInvalid, model.state.copy(publicationValidationError = null))
            worker.drain()
            assertEquals(requestsBeforeInvalid, provider.operations)
            assertTrue(provider.tunnels.isEmpty())

            model.dismissPublicationValidationError()
            assertEquals(beforeInvalid, model.state)
            assertEquals(operationFailure, model.state.error)
            model.publish("Local server", "127.0.0.1", "0", "tcp")
            model.publish("Local server", "127.0.0.1", "8080", "tcp")
            assertNull(model.state.publicationValidationError)
            worker.drain()
            assertEquals(1L, model.state.publicationRevision)
            assertEquals(1, provider.operations.count { it == "register_tunnel" })
        } finally {
            store.clear()
            worker.drain()
        }
        assertTrue(worker.isTerminated)
        assertTrue(provider.tunnels.isEmpty())
    }

    @Test fun successfulPublishWithFailedReloadCompletesFormWithoutRepeatingMutation() {
        val provider = Provider()
        val worker = QueuedWorker()
        val application = RuntimeEnvironment.getApplication()
        application.getSharedPreferences("builtin_tunnel_cleanup_v1", android.content.Context.MODE_PRIVATE)
            .edit().clear().commit()
        val model = BuiltInTunnelModel(application, appId, provider, worker) { action -> action() }
        val store = ViewModelStore().apply { put("tunnels", model) }
        try {
            model.bind(BuiltInTunnelBinding(account, 7))
            worker.drain()
            assertTrue(model.state.loaded)
            provider.failNextListResources = true
            model.publish("Local server", "127.0.0.1", "8080", "tcp")
            worker.drain()
            assertEquals(1L, model.state.publicationRevision)
            assertTrue(model.state.error!!.contains("reload failed"))
            assertEquals(1, provider.operations.count { it == "register_tunnel" })
            assertEquals(1, provider.tunnels.size)
        } finally {
            store.clear()
            worker.drain()
        }
        assertTrue(worker.isTerminated)
        assertTrue(provider.tunnels.isEmpty())
    }
}
