package com.smallthingz.centeral

import android.content.res.Configuration
import android.graphics.Rect
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.ScrollView
import android.widget.TextView
import androidx.core.view.ViewCompat
import androidx.lifecycle.ViewModelStore
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.RuntimeEnvironment
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.text.view.ParagraphView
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

    @Test
    @Config(sdk = [35], manifest = Config.NONE, application = android.app.Application::class,
        qualifiers = "w412dp-h800dp-port-mdpi")
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    fun mixedTunnelPanelKeepsUdpCleanupReachableAtNormalAndLargeText() {
        val tcp = remote().copy(name = "TCP service")
        val udp = remote("udp").copy(deviceId = "desktop_identity_" + "9".repeat(48), serviceId = "e".repeat(32), tunnelId = "f".repeat(32), name = "UDP service")
        val provider = Provider().apply { add(tcp); add(udp) }
        val records = linkedMapOf<Long, JSONObject>()
        val opened = mutableListOf<Pair<Long, String>>()
        val closed = mutableListOf<Long>()
        var pendingClose = false
        val worker = QueuedWorker()
        val application = RuntimeEnvironment.getApplication()
        val preferenceNames = listOf("builtin_tunnel_cleanup_v1", "builtin_persistent_tunnel_operations_v1")
        preferenceNames.forEach { check(application.getSharedPreferences(it, android.content.Context.MODE_PRIVATE).edit().clear().commit()) }
        val forwarding = BuiltInTunnelRequest { binding, json ->
            val request = JSONObject(json)
            val operation = request.getString("operation")
            val operations = setOf("open_persistent_tcp_forward_operation", "get_persistent_tcp_forward_operation",
                "close_persistent_tcp_forward_operation", "retire_persistent_tcp_forward_operations_through",
                "open_persistent_forward_operation", "get_persistent_forward_operation", "close_persistent_forward_operation",
                "retire_persistent_forward_operations_through")
            if (operation !in operations) provider.send(binding, json) else {
                provider.operations += operation
                assertEquals(account, binding.accountId)
                assertEquals(provider.generation, binding.providerGeneration)
                assertEquals(account, request.getString("expected_account"))
                val retiring = operation.startsWith("retire_")
                val generic = !operation.contains("_tcp_")
                val data: Any = if (retiring) JSONObject.NULL else {
                    val transport = if (generic) request.getString("transport") else "tcp"
                    val id = request.getJSONObject("operation_id")
                    val sequence = id.getLong("sequence")
                    records[sequence]?.let { assertEquals(it.optString("transport", "tcp"), transport) }
                    when {
                        operation.startsWith("open_") -> {
                            if (transport == "udp") provider.requireUdpRegistration()
                            check(sequence !in records)
                            opened += sequence to transport
                            val target = request.getJSONObject("target")
                            val tunnel = request.getString("tunnel_id")
                            val exact = if (transport == "udp") udp else tcp
                            assertEquals("account_device", target.getString("type"))
                            assertEquals(exact.accountId, target.getString("public_key"))
                            assertEquals(exact.deviceId, target.getString("device_id"))
                            assertEquals(exact.tunnelId, tunnel)
                            val forward = JSONObject().put("id", "port-$sequence").put("target", target).put("tunnel_id", tunnel)
                                .put("host", "127.0.0.1").put("port", 34567 + sequence.toInt()).put("state", "listening")
                                .put("active_connections", 0).put("accepted_connections", 0).put("pending_cleanup_connections", 0)
                                .put("untracked_cleanup_connections", 0).put("last_error", JSONObject.NULL)
                            JSONObject().put("operation_id", id).put("account_public_key", account).put("provider_instance", "render-provider")
                                .put("provider_current", true).put("phase", "open")
                                .put("request", JSONObject().put("target", target).put("tunnel_id", tunnel).put("local_port", 0))
                                .put("forward", forward).put("close", JSONObject.NULL).put("error", JSONObject.NULL)
                                .also { if (transport == "udp") it.put("transport", "udp").put("udp_close", JSONObject.NULL); records[sequence] = it }
                        }
                        operation.startsWith("get_") -> records.getValue(sequence)
                        else -> records.getValue(sequence).apply {
                            closed += sequence
                            val incomplete = transport == "udp" && pendingClose
                            val forward = getJSONObject("forward")
                            forward.put("state", if (incomplete) "cleanup_pending" else "closed")
                            put("phase", if (incomplete) "closing" else "closed")
                            if (transport == "udp") {
                                put("udp_close", JSONObject().put("forward_id", forward.getString("id"))
                                    .put("local_listener_joined", true).put("local_workers_joined", !incomplete)
                                    .put("local_session_closes_accepted", !incomplete).put("rejected_admissions", 0)
                                    .put("remote_socket_join", "not_observed")
                                    .put("pending_associations", JSONArray().apply { if (incomplete) put(JSONObject()
                                        .put("association_id", "association-$sequence")
                                        .put("operation_id", JSONObject().put("namespace", "9".repeat(32)).put("sequence", sequence))
                                        .put("session_id", "session-$sequence")) })
                                    .put("untracked_cleanup_associations", 0).put("last_error", JSONObject.NULL))
                            } else put("close", JSONObject().put("forward_id", forward.getString("id"))
                                .put("local_closed", true).put("remote_confirmed", true).put("pending_connections", JSONArray())
                                .put("untracked_cleanup_connections", 0).put("last_error", JSONObject.NULL))
                        }
                    }
                }
                JSONObject().put("result", if (retiring) "applied" else if (generic) "forward_operation" else "persistent_forward_operation")
                    .put("provider_generation", provider.generation).put("data", data).toString()
            }
        }
        val model = BuiltInTunnelModel(application, appId, forwarding, worker) { it() }
        val store = ViewModelStore().apply { put("tunnels-render", model) }
        val controller = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
        val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
        val frameDelay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
        var host: BuiltInTunnels? = null
        var presentation: CenteralNativeUi? = null
        var restoreConfiguration: (() -> Unit)? = null
        var primaryFailure: Throwable? = null
        try {
            org.robolectric.shadows.ShadowChoreographer.setPaused(true)
            org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            val binding = BuiltInTunnelBinding(account, 7)
            model.bind(binding); worker.drain()
            model.open(tcp); worker.drain()
            assertNull(model.state.error)
            val resources = activity.resources
            val originalConfiguration = Configuration(resources.configuration)
            @Suppress("DEPRECATION")
            fun updateConfiguration(configuration: Configuration) {
                resources.updateConfiguration(configuration, resources.displayMetrics)
            }
            restoreConfiguration = { updateConfiguration(originalConfiguration) }
            var fontScale = 1f
            var dark = false
            var expectedPalette = ReverbDesign.appearance.resolveColorScheme(activity, dark)
            fun mount(scale: Float, darkTheme: Boolean) {
                if (host == null || fontScale != scale) {
                    val saved = host?.saveState()
                    host?.close()
                    presentation?.close()
                    updateConfiguration(Configuration(originalConfiguration).apply { this.fontScale = scale })
                    val ui = CenteralNativeUi(activity, darkTheme)
                    presentation = ui
                    host = BuiltInTunnels(ui, model, saved).apply {
                        setPaddingRelative(16, 0, 16, 0)
                        bind(binding, enabled = true)
                        activity.setContentView(this)
                        ui.bindWindow(this)
                    }
                } else {
                    checkNotNull(presentation).setDark(darkTheme)
                }
                fontScale = scale
                dark = darkTheme
                expectedPalette = ReverbDesign.appearance.resolveColorScheme(activity, darkTheme)
            }
            mount(1f, false)
            val decor = activity.window.decorView
            fun views(root: View): List<View> = buildList {
                fun visit(view: View) {
                    if (view.visibility != View.VISIBLE) return
                    add(view)
                    if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
                }
                visit(root)
            }
            fun all() = views(checkNotNull(host))
            fun renderedText(view: View): String? = when (view) {
                is ParagraphView -> view.getText()
                is TextView -> view.text.toString()
                else -> null
            }
            fun hasText(view: View, label: String) = renderedText(view) == label
            fun text(label: String) = all().single { hasText(it, label) }
            fun action(label: String) = all().filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == label }
            fun scrolling() = all().filterIsInstance<ScrollView>().single()
            fun bounds(view: View): Rect {
                val location = IntArray(2)
                view.getLocationInWindow(location)
                return Rect(location[0], location[1], location[0] + view.width, location[1] + view.height)
            }
            fun visible(view: View): Boolean {
                val viewport = bounds(scrolling())
                val target = bounds(view)
                return view.isAttachedToWindow && view.isShown && !target.isEmpty && viewport.contains(target)
            }
            fun frame(label: String, failureDiagnostics: ((String) -> Unit)? = null, ready: () -> Boolean) {
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                var previous: List<List<Int>>? = null
                var iterations = 0
                var lastSettled = false
                do {
                    iterations++
                    org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    decor.forceLayout()
                    decor.measure(View.MeasureSpec.makeMeasureSpec(412, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(800, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, 412, 800)
                    val root = checkNotNull(host)
                    val hierarchy = generateSequence(root as View) { it.parent as? View }.toList()
                    val geometry = hierarchy.map {
                        listOf(it.left, it.top, it.width, it.height, it.measuredWidth, it.measuredHeight)
                    }
                    lastSettled = root.width == 412 && root.height == 800 && geometry == previous && hierarchy.all {
                        !it.isLayoutRequested && it.width > 0 && it.height > 0 && it.width == it.measuredWidth && it.height == it.measuredHeight
                    }
                    val environment = checkNotNull(presentation).environment
                    if (lastSettled && environment.textDensity.fontScale == fontScale &&
                        environment.palette == expectedPalette && ready()) return
                    previous = geometry
                    Thread.sleep(2)
                } while (System.nanoTime() < deadline)
                val failure = AssertionError("Tunnels did not reach $label; no layout or focus pass established")
                try {
                    failureDiagnostics?.invoke("iterations=$iterations settled=$lastSettled geometry=$previous " +
                        "font=${presentation?.environment?.textDensity?.fontScale}/$fontScale dark=$dark")
                } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                throw failure
            }
            fun reveal(label: String, scoped: (() -> View)? = null) {
                fun target() = scoped?.invoke() ?: runCatching { action(label) }.getOrElse { text(label) }
                repeat(6) {
                    if (visible(target())) return
                    val viewport = scrolling()
                    val maximum = (viewport.getChildAt(0).height - viewport.height).coerceAtLeast(0)
                    val delta = bounds(target()).centerY() - bounds(viewport).centerY()
                    val destination = (viewport.scrollY + delta).coerceIn(0, maximum)
                    assertTrue(viewport.createAccessibilityNodeInfo().isScrollable)
                    viewport.scrollTo(0, destination)
                    frame("scroll to $label") { scrolling().scrollY == destination }
                }
                assertTrue("Text and control must be scroll reachable: $label", visible(target()))
            }
            data class Line(val start: Int, val end: Int, val visibleEnd: Int, val ellipsized: Boolean,
                            val left: Float, val right: Float, val top: Float, val bottom: Float)
            fun fullText(label: String, scoped: (() -> View)? = null) {
                reveal(label, scoped)
                val node = scoped?.invoke() ?: text(label)
                assertEquals(label, renderedText(node))
                val lines = when (node) {
                    is ParagraphView -> {
                        val layout = requireNotNull(node.createOriginalSemanticsParagraph())
                        assertFalse(layout.didExceedMaxLines)
                        assertTrue(layout.width > 0 && layout.width <= node.width && layout.height > 0 && layout.height <= node.height)
                        List(layout.lineCount) { line ->
                            Line(layout.getLineStart(line), layout.getLineEnd(line), layout.getLineEnd(line, visibleEnd = true),
                                layout.isLineEllipsized(line), layout.getLineLeft(line), layout.getLineRight(line),
                                layout.getLineTop(line), layout.getLineBottom(line))
                        }
                    }
                    is TextView -> {
                        val layout = requireNotNull(node.layout)
                        assertEquals(label, layout.text.toString())
                        assertTrue(layout.width in 1..node.width && layout.height in 1..node.height)
                        List(layout.lineCount) { line ->
                            Line(layout.getLineStart(line), layout.getLineEnd(line), layout.getLineVisibleEnd(line),
                                layout.getEllipsisCount(line) != 0, layout.getLineLeft(line), layout.getLineRight(line),
                                layout.getLineTop(line).toFloat(), layout.getLineBottom(line).toFloat())
                        }
                    }
                    else -> error("Missing text layout for $label")
                }
                assertTrue(lines.isNotEmpty())
                var covered = 0
                lines.forEach { line ->
                    assertEquals(covered, line.start)
                    assertTrue(line.end in line.start..label.length && line.visibleEnd in line.start..line.end && !line.ellipsized)
                    assertTrue(label.substring(line.visibleEnd, line.end).all { it.isWhitespace() })
                    assertTrue(line.left >= 0f && line.right <= node.width.toFloat())
                    assertTrue(line.top >= 0f && line.bottom <= node.height.toFloat())
                    covered = line.end
                }
                assertEquals(label.length, covered)
                assertTrue(visible(node))
            }
            fun disabled(view: View) = !view.createAccessibilityNodeInfo().isEnabled
            fun activate(view: View) = view.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            fun focus(label: String) {
                fullText(label)
                reveal(label) { action(label) }
                assertTrue(action(label).requestFocusFromTouch())
                frame("keyboard focus on $label") { action(label).isFocused && visible(action(label)) && visible(text(label)) }
            }
            fun click(label: String) {
                fullText(label)
                assertFalse(disabled(action(label)))
                assertTrue(activate(action(label)))
            }
            fun capture(name: String) {
                System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(image))
                        val file = java.io.File(directory, name)
                        assertTrue("Capture must use a fresh path", file.createNewFile())
                        file.outputStream().use { assertTrue(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { image.recycle() }
                }
            }
            fun identityTag(remote: TunnelDescriptor) = "shared-service:${remote.accountId}:${remote.deviceId}:${remote.serviceId}:${remote.tunnelId}:${remote.transport}"
            fun identityCard(remote: TunnelDescriptor) = all().single { it.tag == identityTag(remote) }
            fun identityNodes(remote: TunnelDescriptor) = views(identityCard(remote))
            fun identityText(remote: TunnelDescriptor, label: String) = identityNodes(remote).single { hasText(it, label) }
            fun details(remote: TunnelDescriptor) = identityNodes(remote).filterIsInstance<NativeMaterialButtonView>().single {
                it.contentDescription == "Identity details for " + remote.name
            }
            fun expanded(remote: TunnelDescriptor) = ViewCompat.getStateDescription(details(remote)) == "Expanded"
            fun identityAbsent(remote: TunnelDescriptor) = identityNodes(remote).none {
                hasText(it, "Account " + remote.accountId) || hasText(it, "Device " + remote.deviceId)
            }
            fun identityPreviews(remote: TunnelDescriptor) {
                assertFalse(expanded(remote))
                assertTrue(identityAbsent(remote))
                for ((label, full) in listOf("Account bbbbbbbb…bbbb" to "Account " + remote.accountId,
                    "Device desktop_…9999" to "Device " + remote.deviceId)) {
                    fullText(label) { identityText(remote, label) }
                    assertEquals(full, identityText(remote, label).createAccessibilityNodeInfo().contentDescription?.toString())
                }
            }
            fun reachableTouchTarget(view: View): Boolean {
                val touch = bounds(view)
                return touch.width() >= 48 && touch.height() >= 48 && visible(view)
            }
            fun focusDetails(remote: TunnelDescriptor): NativeMaterialButtonView {
                val label = if (expanded(remote)) "Hide details" else "Details"
                fullText(label) { identityText(remote, label) }
                reveal(label) { details(remote) }
                assertTrue(details(remote).requestFocusFromTouch())
                frame("owned identity keyboard focus") { details(remote).isFocused && visible(details(remote)) }
                assertTrue(reachableTouchTarget(details(remote)))
                return details(remote)
            }
            frame("initial mixed-service catalog") { all().any { hasText(it, "Open UDP port") } }
            controller.windowFocusChanged(true)
            frame("owned window focus") { checkNotNull(host).hasWindowFocus() }
            val presentations = listOf(false to "light", true to "dark").flatMap { (mode, name) ->
                listOf(1f, 2f).map { scale -> Triple(mode, name, scale) }
            }
            for ((mode, themeName, scale) in presentations) {
                mount(scale, mode)
                frame("$themeName theme, font scale $scale") { all().any { hasText(it, "Open UDP port") } }
                fullText("TCP · Local listener")
                fullText("This address accepts repeated TCP connections. Each connection checks access to the remote service.")
                identityPreviews(udp)
                val retainedDetails = focusDetails(udp)
                val beforeDisclosure = provider.operations.toList()
                assertTrue(activate(retainedDetails))
                // Keep the activation and simultaneous visibility check free of test scroll or focus correction.
                frame("expanded identities and actions naturally visible together", failureDiagnostics = { frameFacts ->
                    fun fact(block: () -> Any?): String = runCatching { block().toString() }
                        .getOrElse { "unavailable:${it.javaClass.simpleName}" }
                    fun nodeFacts(find: () -> View): String = fact {
                        val node = find()
                        "id=${System.identityHashCode(node)} attached=${node.isAttachedToWindow} bounds=${bounds(node)} " +
                            "visible=${visible(node)} focused=${node.isFocused} disabled=${disabled(node)}"
                    }
                    println("IDENTITY_VISIBILITY_FAILURE $frameFacts expectedDetailsId=${System.identityHashCode(retainedDetails)} " +
                        "expanded=${fact { expanded(udp) }} busy=${model.state.busy} " +
                        "viewport=${fact { bounds(scrolling()) }} scroll=${fact { scrolling().scrollY }}")
                    println("IDENTITY_VISIBILITY_ROOTS " + fact {
                        generateSequence(checkNotNull(host) as View) { it.parent as? View }.take(8).map {
                            "window=${it.hasWindowFocus()} touchMode=${it.isInTouchMode} bounds=${bounds(it)} requested=${it.isLayoutRequested}"
                        }.toList()
                    })
                    println("IDENTITY_VISIBILITY_ACCOUNT " + nodeFacts { identityText(udp, "Account " + udp.accountId) })
                    println("IDENTITY_VISIBILITY_DEVICE " + nodeFacts { identityText(udp, "Device " + udp.deviceId) })
                    println("IDENTITY_VISIBILITY_DETAILS " + nodeFacts { details(udp) })
                    println("IDENTITY_VISIBILITY_OPEN " + nodeFacts { action("Open UDP port") })
                    check(decor.width == 412 && decor.height == 800) { "Unexpected owned failure capture geometry" }
                    capture("tunnels-identity-visibility-failure-$themeName-412x800-font${scale.toInt()}.png")
                }) {
                    val nodes = identityNodes(udp)
                    val fullAccount = nodes.singleOrNull { hasText(it, "Account " + udp.accountId) }
                    val fullDevice = nodes.singleOrNull { hasText(it, "Device " + udp.deviceId) }
                    fullAccount != null && fullDevice != null && expanded(udp) &&
                        details(udp) === retainedDetails && retainedDetails.isFocused &&
                        visible(fullAccount) && visible(fullDevice) &&
                        listOf(retainedDetails, action("Open UDP port")).all(::reachableTouchTarget)
                }
                fullText("Account " + udp.accountId) { identityText(udp, "Account " + udp.accountId) }
                fullText("Device " + udp.deviceId) { identityText(udp, "Device " + udp.deviceId) }
                assertSame(retainedDetails, focusDetails(udp))
                capture("tunnels-identity-expanded-$themeName-412x800-font${scale.toInt()}.png")
                val retainedAction = { activate(retainedDetails) }
                model.refresh()
                frame("busy identity remains focused") { model.state.busy && expanded(udp) && details(udp) === retainedDetails &&
                    disabled(retainedDetails) && retainedDetails.isFocused }
                val busyState = model.state
                assertFalse(activate(details(udp)))
                assertFalse(retainedAction())
                frame("busy disclosure activation suppressed") { expanded(udp) && details(udp) === retainedDetails && retainedDetails.isFocused }
                assertSame(busyState, model.state)
                assertEquals(beforeDisclosure, provider.operations)
                worker.drain()
                frame("identity refresh recovered") { !model.state.busy && expanded(udp) && details(udp) === retainedDetails &&
                    !disabled(retainedDetails) && retainedDetails.isFocused }
                assertNull(model.state.error)
                val afterRefresh = provider.operations.toList()
                assertTrue(retainedAction())
                // The retained native target dispatches through its current accessibility action after Refresh.
                frame("current identity callback collapses and retains focus") { !expanded(udp) && details(udp) === retainedDetails &&
                    retainedDetails.isFocused && identityAbsent(udp) }
                worker.drain()
                assertEquals(afterRefresh, provider.operations)
                focus("Open UDP port")
                capture("tunnels-open-control-$themeName-412x800-font${scale.toInt()}.png")
                click("Open UDP port")
                frame("queued UDP opening") { model.state.busy && disabled(action("Open UDP port")) }
                worker.drain()
                frame("mixed open ports") { !model.state.busy && all().any { hasText(it, "Stop local UDP port") } }
                assertNull(model.state.error)
                assertEquals(listOf("tcp", "udp"), model.state.persistentForwards.map { it.transport })
                val udpId = model.state.persistentForwards.single { it.transport == "udp" }.id
                fullText("UDP · Local port")
                fullText("Ready for local UDP clients")
                fullText("0 active clients · 0 clients admitted")
                fullText("Stop closes this local port. It does not stop the service on the other device.")
                focus("Stop local UDP port")
                capture("tunnels-mixed-open-$themeName-412x800-font${scale.toInt()}.png")
                pendingClose = true
                click("Stop local UDP port")
                frame("queued UDP Stop") { model.state.busy && disabled(action("Stop local UDP port")) }
                worker.drain()
                frame("retained UDP cleanup") { !model.state.busy && model.state.error != null && all().any { hasText(it, "Retry cleanup") } }
                assertEquals(udpId, model.state.persistentForwards.single { it.transport == "udp" }.id)
                fullText("Finishing local UDP cleanup")
                fullText("1 UDP client(s) still need cleanup.")
                focus("Retry cleanup")
                val cleanupError = requireNotNull(model.state.error)
                fullText(cleanupError)
                capture("tunnels-cleanup-error-$themeName-412x800-font${scale.toInt()}.png")
                pendingClose = false
                click("Retry cleanup")
                worker.drain()
                frame("UDP Stop completed") { !model.state.busy && model.state.notice == "UDP port stopped." }
                assertNull(model.state.error)
                assertEquals(listOf("tcp"), model.state.persistentForwards.map { it.transport })
                assertFalse(all().any { hasText(it, "Stop local UDP port") || hasText(it, "Retry cleanup") })
                fullText("UDP port stopped.")
                capture("tunnels-stopped-$themeName-412x800-font${scale.toInt()}.png")
            }
            assertEquals(listOf(1L to "tcp", 2L to "udp", 3L to "udp", 4L to "udp", 5L to "udp"), opened)
            assertEquals(listOf(2L, 2L, 3L, 3L, 4L, 4L, 5L, 5L), closed)
            assertFalse(provider.operations.contains("open_local_tcp_forward"))
            // Context changes follow the original sixteen capture/transport checks. Close the
            // remaining TCP port through its normal owner before testing binding replacement.
            model.closePersistent(model.state.persistentForwards.single { it.transport == "tcp" })
            worker.drain()
            frame("original TCP normally closed") { !model.state.busy && model.state.persistentForwards.isEmpty() }
            assertTrue(records.values.all { it.getString("phase") == "closed" })
            focusDetails(udp)
            assertTrue(activate(details(udp)))
            frame("identity open before descriptor replacement") { expanded(udp) }
            val oldDescriptorNode = details(udp)
            val replacement = udp.copy(tunnelId = "8".repeat(32), name = "Replacement UDP service")
            provider.add(replacement)
            model.refresh(); worker.drain()
            frame("replacement descriptor starts collapsed") { replacement in model.state.catalog.remote &&
                all().any { it.tag == identityTag(replacement) } }
            assertFalse(expanded(replacement)); assertTrue(identityAbsent(replacement))
            val replacementState = model.state
            val replacementCalls = provider.operations.toList()
            assertFalse(oldDescriptorNode.isAttachedToWindow)
            assertTrue(all().none { it === oldDescriptorNode })
            assertTrue(details(replacement) !== oldDescriptorNode)
            frame("replacement identity stays collapsed") { !expanded(replacement) && identityAbsent(replacement) }
            assertSame(replacementState, model.state)
            worker.drain(); assertEquals(replacementCalls, provider.operations)
            val removedNode = details(replacement)
            provider.values.remove(replacement.resourceId); provider.resources.remove(replacement.resourceId)
            model.refresh(); worker.drain()
            frame("removed descriptor absent") { replacement !in model.state.catalog.remote && all().none {
                it.tag == identityTag(replacement)
            } }
            val removedState = model.state
            assertFalse(removedNode.isAttachedToWindow)
            assertTrue(all().none { it === removedNode })
            assertSame(removedState, model.state)
            provider.add(udp); model.refresh(); worker.drain()
            frame("reintroduced descriptor starts collapsed") { udp in model.state.catalog.remote &&
                all().any { it.tag == identityTag(udp) } }
            assertFalse(expanded(udp)); assertTrue(identityAbsent(udp))
            focusDetails(udp)
            assertTrue(activate(details(udp)))
            frame("identity open before generation replacement") { expanded(udp) }
            val oldBindingNode = details(udp)
            val sameModelSnapshot = model.state
            val nextBinding = binding.copy(accountGeneration = binding.accountGeneration + 1)
            checkNotNull(host).bind(nextBinding, enabled = true)
            frame("new presentation binding starts collapsed") { !expanded(udp) && identityAbsent(udp) }
            assertSame(sameModelSnapshot, model.state)
            assertFalse(oldBindingNode.isAttachedToWindow)
            assertTrue(all().none { it === oldBindingNode })
            assertTrue(details(udp) !== oldBindingNode)
            frame("new binding remains collapsed before model refresh") { !expanded(udp) && identityAbsent(udp) }
            assertSame(sameModelSnapshot, model.state)
            model.bind(nextBinding); worker.drain()
            frame("new generation catalog ready") { !model.state.busy && udp in model.state.catalog.remote &&
                all().any { it.tag == identityTag(udp) } }
            assertFalse(expanded(udp)); assertTrue(identityAbsent(udp))
            assertNull(model.state.error)
            assertEquals(listOf(1L to "tcp", 2L to "udp", 3L to "udp", 4L to "udp", 5L to "udp"), opened)
            assertEquals(listOf(2L, 2L, 3L, 3L, 4L, 4L, 5L, 5L, 1L), closed)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { host?.close() }, { presentation?.close() }, { controller.close() }, { restoreConfiguration?.invoke() },
                {
                    pendingClose = false
                    worker.drain()
                    model.state.persistentForwards.toList().forEach { model.closePersistent(it); worker.drain() }
                    assertTrue("All fixture ports close through their original model", model.state.persistentForwards.isEmpty())
                    assertTrue(records.values.all { it.getString("phase") == "closed" })
                },
                { store.clear() }, { worker.drain(); assertTrue(worker.isTerminated) },
                { org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { org.robolectric.shadows.ShadowChoreographer.setFrameDelay(frameDelay) },
                { org.robolectric.shadows.ShadowChoreographer.setPaused(paused) },
                { preferenceNames.forEach { check(application.getSharedPreferences(it, android.content.Context.MODE_PRIVATE).edit().clear().commit()) } },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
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
