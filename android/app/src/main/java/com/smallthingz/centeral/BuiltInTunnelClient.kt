package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

internal data class BuiltInTunnelBinding(val accountId: String, val accountGeneration: Long,
    val providerGeneration: String? = null)

internal fun interface BuiltInTunnelRequest {
    fun send(binding: BuiltInTunnelBinding, requestJson: String): String
}

internal data class TunnelDescriptor(
    val accountId: String,
    val deviceId: String,
    val serviceId: String,
    val tunnelId: String,
    val name: String,
    val transport: String,
    val active: Boolean,
) {
    val resourceId: String get() = "tunnels/$deviceId/$serviceId"
    fun json() = JSONObject().put("schema", 1).put("account_id", accountId)
        .put("device_id", deviceId).put("service_id", serviceId).put("tunnel_id", tunnelId)
        .put("display_name", name).put("transport", transport).put("active", active)

    fun target(localAccount: String): JSONObject = if (accountId == localAccount) {
        JSONObject().put("type", "device").put("device_id", deviceId)
    } else {
        JSONObject().put("type", "account_device").put("public_key", accountId).put("device_id", deviceId)
    }

    companion object {
        fun parse(resource: String, bytes: JSONArray): TunnelDescriptor? = runCatching {
            require(bytes.length() in 1..8192)
            val raw = ByteArray(bytes.length()) { index ->
                val value = bytes.getInt(index)
                require(value in 0..255)
                value.toByte()
            }
            val value = JSONObject(raw.decodeToString(throwOnInvalidSequence = true))
            require(value.getInt("schema") == 1)
            val descriptor = TunnelDescriptor(value.getString("account_id"), value.getString("device_id"),
                value.getString("service_id"), value.getString("tunnel_id"), value.getString("display_name"),
                value.getString("transport"), value.getBoolean("active"))
            require(Regex("[0-9a-f]{64}").matches(descriptor.accountId))
            require(Regex("[A-Za-z0-9_-]{1,256}").matches(descriptor.deviceId))
            require(Regex("[0-9a-f]{32}").matches(descriptor.serviceId))
            require(Regex("[0-9a-f]{32}").matches(descriptor.tunnelId))
            require(descriptor.name.isNotBlank() && descriptor.name.codePointCount(0, descriptor.name.length) <= 240 && descriptor.name.encodeToByteArray().size <= 256 && descriptor.name.none(Char::isISOControl))
            require(descriptor.transport in setOf("tcp", "udp"))
            require(resource == descriptor.resourceId)
            descriptor
        }.getOrNull()
    }
}

internal data class LocalBuiltInTunnel(val descriptor: TunnelDescriptor?, val id: String, val name: String,
    val transport: String, val host: String, val port: Int, val allowedGroups: Set<String>, val sharedGroups: Set<String>)
internal data class BuiltInTunnelGroup(val id: String, val name: String, val canShare: Boolean)
internal data class BuiltInTunnelCatalog(val local: List<LocalBuiltInTunnel>, val remote: List<TunnelDescriptor>,
    val groups: List<BuiltInTunnelGroup>)
internal data class BuiltInForward(val id: String, val sessionId: String, val name: String, val host: String,
    val port: Int, val status: String = "requested")
internal data class TunnelCleanup(val descriptor: TunnelDescriptor? = null, val forward: BuiltInForward? = null)

internal interface BuiltInTunnelJournal {
    fun records(accountId: String): List<TunnelCleanup>
    fun remember(accountId: String, record: TunnelCleanup)
    fun forget(accountId: String, record: TunnelCleanup)
}

internal class BuiltInTunnelFailure(val code: String, message: String) : IllegalStateException(message)

/** Fixed feature namespace and account-bound calls; no exported IPC identity exceptions. */
internal class BuiltInTunnelClient(
    private val appId: String,
    val binding: BuiltInTunnelBinding,
    private val request: BuiltInTunnelRequest,
    private val journal: BuiltInTunnelJournal,
    private val stillCurrent: () -> Boolean,
) {
    private var providerGeneration: String? = null
    private var eventSequence = 0L
    private val sessionStatuses = mutableMapOf<String, String>()
    private val warnings = linkedSetOf<String>()
    private val livePublications = linkedMapOf<String, TunnelDescriptor>()
    private val liveForwards = linkedMapOf<String, BuiltInForward>()
    private var persistent: PersistentTunnelClient? = null
    private val retainedPersistent = mutableListOf<PersistentTunnelClient>()
    private var persistentJournal: PersistentTunnelJournal? = null
    fun enablePersistent(journal: PersistentTunnelJournal) {
        check(persistentJournal == null)
        persistentJournal = journal
    }

    init {
        require(appId == "com.smallthingz.centeral.tunnels" || appId == "com.smallthingz.centeral.tunnels.qa")
        require(Regex("[0-9a-f]{64}").matches(binding.accountId))
    }

    private fun send(value: JSONObject, expected: String, cleanup: Boolean = false, missingOk: Boolean = false,
        cleanupDeadline: Long? = null, onSuccess: (JSONObject) -> Unit = {}): JSONObject {
        if (!cleanup) check(stillCurrent()) { "The account session changed. Reopen Tunnels." }
        check(cleanupDeadline == null || System.nanoTime() < cleanupDeadline) { "Tunnel cleanup will continue when you retry." }
        val response = JSONObject(request.send(binding, value.toString()))
        if (response.optString("result") == "error") {
            val error = response.optJSONObject("data")
            val code = error?.optString("code").orEmpty()
            if (missingOk && code == "not_found") return response
            throw BuiltInTunnelFailure(code, error?.optString("message") ?: "Centeral rejected the request.")
        }
        check(response.optString("result") == expected) { "Centeral returned an unexpected tunnel response." }
        onSuccess(response)
        val actual = response.optString("provider_generation")
        check(Regex("[0-9a-f]{64}").matches(actual)) { "Centeral did not identify its current provider session." }
        if (!cleanup) {
            check(providerGeneration == null || providerGeneration == actual) {
                "Centeral restarted. Refresh Tunnels before continuing."
            }
            providerGeneration = actual
        }
        return response
    }

    private fun operation(name: String) = JSONObject().put("operation", name)
    fun refreshSession() {
        check(stillCurrent()) { "The account session changed. Reopen Tunnels." }
        val reply = JSONObject(request.send(binding, operation("get_identity").toString()))
        if (reply.optString("result") == "error") {
            val failure = reply.optJSONObject("data")
            throw BuiltInTunnelFailure(failure?.optString("code").orEmpty(), failure?.optString("message") ?: "Centeral is unavailable.")
        }
        check(reply.optString("result") == "identity") { "Centeral returned an unexpected identity response." }
        check(reply.getJSONObject("data").getString("public_key") == binding.accountId) { "The Centeral account changed." }
        val actual = reply.optString("provider_generation")
        check(Regex("[0-9a-f]{64}").matches(actual)) { "Centeral did not identify its current provider session." }
        if (providerGeneration != null && providerGeneration != actual) {
            val previous = persistent
            runCatching { closeOwned() }.onFailure {
                warnings += "Earlier tunnel cleanup remains saved while the new Provider history is checked."
            }
            if (previous != null && persistent === previous) {
                if (previous !in retainedPersistent) retainedPersistent += previous
                persistent = null
            }
            eventSequence = 0
            sessionStatuses.clear()
        }
        providerGeneration = actual
        if (persistent == null && persistentJournal != null) {
            persistent = PersistentTunnelClient(binding.copy(providerGeneration = actual), request, checkNotNull(persistentJournal), stillCurrent)
        }
        // Query the new Provider's durable history even when cleanup through the old
        // exact owner failed. This reader never replays an old Open.
        val historyFailure = runCatching { persistent?.refresh() }.exceptionOrNull()
        val legacyFailure = runCatching { recover() }.exceptionOrNull()
        (historyFailure ?: legacyFailure)?.let { failure ->
            if (historyFailure != null && legacyFailure != null) failure.addSuppressed(legacyFailure)
            throw failure
        }
    }

    fun forwardIds(): Set<String> = liveForwards.keys.toSet()
    fun persistentForwards(): List<PersistentTunnelView> = persistent?.views().orEmpty()
    fun openPersistent(remote: TunnelDescriptor) {
        recover()
        check(descriptor(remote.resourceId) == remote && remote.active) { "This service changed. Refresh before opening it." }
        checkNotNull(persistent) { "Refresh Tunnels before opening a connection." }.open(remote)
    }
    fun closePersistent(id: String) { checkNotNull(persistent).close(id) }
    fun pollPersistent() { persistent?.refresh() }
    fun takeWarnings(): List<String> = warnings.toList().also { warnings.clear() }

    private fun register() {
        send(operation("register_app").put("display_name", "Centeral Tunnels")
            .put("protocols", JSONArray().put("centeral.tunnel.udp")), "app")
    }

    private fun bytes(descriptor: TunnelDescriptor) = JSONArray().apply {
        descriptor.json().toString().encodeToByteArray().forEach { put(it.toInt() and 255) }
    }

    private fun put(descriptor: TunnelDescriptor, cleanup: Boolean = false, missingOk: Boolean = false, cleanupDeadline: Long? = null) {
        send(operation("kv_put").put("resource_id", descriptor.resourceId).put("key", "descriptor")
            .put("value", bytes(descriptor)), "applied", cleanup, missingOk, cleanupDeadline)
    }

    private fun descriptor(resourceId: String): TunnelDescriptor? {
        val response = try {
            send(operation("kv_get_snapshot_range").put("resource_id", resourceId).put("key", "descriptor")
                .put("offset", 0).put("length", 8192), "value_range")
        } catch (failure: BuiltInTunnelFailure) {
            if (failure.code == "not_found" || failure.code == "permission_denied") return null
            throw failure
        }
        val data = response.getJSONObject("data")
        if (data.optLong("total_size", 8193) !in 1..8192) return null
        return data.optJSONArray("value")?.let { TunnelDescriptor.parse(resourceId, it) }
    }

    fun recover() {
        val deadline = System.nanoTime() + 15_000_000_000L
        journal.records(binding.accountId).forEach { record ->
            if (record.descriptor?.tunnelId in livePublications || record.forward?.id in liveForwards) return@forEach
            try { retire(record, deadline) } catch (cause: Throwable) {
                val failure = IllegalStateException("Some earlier tunnel cleanup is still pending. Retry cleanup before publishing or opening another tunnel.")
                failure.addSuppressed(cause)
                throw failure
            }
        }
    }

    fun load(): BuiltInTunnelCatalog {
        register()
        val devices = send(operation("list_devices"), "devices").getJSONArray("data").objects()
        val device = devices.singleOrNull { it.optBoolean("current") } ?: error("Centeral has no current device.")
        val deviceId = device.getString("id")
        val resources = send(operation("list_resources"), "resources").getJSONArray("data").objects()
        val descriptors = resources.mapNotNull { resource ->
            val key = resource.optJSONObject("key") ?: return@mapNotNull null
            val metadata = resource.optJSONObject("metadata") ?: return@mapNotNull null
            if (key.optString("app_id") != appId || resource.optString("kind") != "key_value" ||
                metadata.optString("kind") != "centeral.tunnel" || metadata.optString("schema") != "1") return@mapNotNull null
            descriptor(key.optString("resource_id"))
        }
        val localDescriptors = descriptors.filter { it.accountId == binding.accountId && it.deviceId == deviceId }
        val groupRecords = send(operation("list_groups"), "groups").getJSONArray("data").objects()
        val local = send(operation("list_tunnels"), "tunnels").getJSONArray("data").objects().mapNotNull { tunnel ->
            val id = tunnel.getString("id")
            val descriptor = localDescriptors.firstOrNull { it.tunnelId == id } ?: return@mapNotNull null
            LocalBuiltInTunnel(descriptor, id,
                tunnel.getString("display_name"), tunnel.getString("transport"), tunnel.getString("host"),
                tunnel.getInt("port"), tunnel.optJSONArray("allowed")?.objects().orEmpty()
                    .filter { it.optString("type") == "group" }.map { it.getString("group_id") }.toSet(),
                groupRecords.filter { group -> group.optJSONArray("resources")?.objects().orEmpty().any { resource ->
                    resource.optString("app_id") == appId && resource.optString("resource_id") == descriptor.resourceId
                } }.map { it.getString("id") }.toSet())
        }
        val groups = groupRecords.map { group ->
            val role = group.optJSONArray("members")?.objects().orEmpty()
                .firstOrNull { it.optString("public_key") == binding.accountId }?.optString("role")
            BuiltInTunnelGroup(group.getString("id"), group.getString("name"), role == "admin")
        }
        val remote = descriptors.filter { it.active && !(it.accountId == binding.accountId && it.deviceId == deviceId) }
            .distinctBy { Triple(it.accountId, it.deviceId, it.serviceId) }.sortedBy { it.name.lowercase() }
        return BuiltInTunnelCatalog(local, remote, groups)
    }

    fun publish(name: String, host: String, port: Int, transport: String) {
        val label = name.trim()
        require(label.isNotBlank() && label.codePointCount(0, label.length) <= 240 && label.encodeToByteArray().size <= 256 && label.none(Char::isISOControl)) { "Use a shorter service name (at most 240 characters and 256 UTF-8 bytes)." }
        require(host.isNotBlank() && host.length <= 253 && host.none { it.isWhitespace() || it.isISOControl() }) { "Enter a host name or IP address without spaces." }
        require(port in 1..65535) { "Enter a port between 1 and 65535." }
        require(transport in setOf("tcp", "udp"))
        recover()
        register()
        val device = send(operation("list_devices"), "devices").getJSONArray("data").objects()
            .singleOrNull { it.optBoolean("current") } ?: error("Centeral has no current device.")
        val descriptor = TunnelDescriptor(binding.accountId, device.getString("id"),
            UUID.randomUUID().toString().replace("-", ""), UUID.randomUUID().toString().replace("-", ""),
            label, transport, true)
        val cleanup = TunnelCleanup(descriptor = descriptor)
        journal.remember(binding.accountId, cleanup)
        try {
            send(operation("register_tunnel").put("id", descriptor.tunnelId).put("display_name", label)
                .put("transport", transport).put("host", host).put("port", port), "tunnel")
            send(operation("register_resource").put("id", descriptor.resourceId).put("display_name", label)
                .put("kind", "key_value").put("metadata", JSONObject().put("kind", "centeral.tunnel").put("schema", "1")), "resource")
            put(descriptor)
            check(stillCurrent()) { "The account session changed while publishing." }
            livePublications[descriptor.tunnelId] = descriptor
        } catch (failure: Throwable) {
            runCatching { retire(cleanup) }.exceptionOrNull()?.let(failure::addSuppressed)
            throw failure
        }
    }

    fun setGroup(local: LocalBuiltInTunnel, group: BuiltInTunnelGroup, allowed: Boolean) {
        val descriptor = requireNotNull(local.descriptor) { "This tunnel has no current catalog record. Remove it and publish again." }
        require(group.canShare) { "Only a group admin can share a service." }
        // Each operation is independently recoverable; the row is reloaded even on a partial failure.
        send(operation("set_tunnel_access").put("tunnel_id", local.id)
            .put("target", JSONObject().put("type", "group").put("group_id", group.id)).put("allowed", allowed), "applied")
        send(operation(if (allowed) "share_resource" else "unshare_resource")
            .put("group_id", group.id).put("resource_id", descriptor.resourceId), "applied")
    }

    fun remove(local: LocalBuiltInTunnel) {
        val descriptor = local.descriptor
        if (descriptor == null) {
            send(operation("remove_tunnel").put("tunnel_id", local.id), "applied", missingOk = true)
        } else {
            val cleanup = TunnelCleanup(descriptor = descriptor)
            journal.remember(binding.accountId, cleanup)
            livePublications.remove(local.id)
            retire(cleanup)
        }
        livePublications.remove(local.id)
    }

    fun open(remote: TunnelDescriptor): BuiltInForward {
        require(remote.transport == "tcp") { "Local forwarding is currently available for TCP services." }
        recover()
        check(descriptor(remote.resourceId) == remote && remote.active) { "This service changed. Refresh before opening it." }
        poll(emptyList())
        var returned: BuiltInForward? = null
        try {
            send(operation("open_local_tcp_forward").put("target", remote.target(binding.accountId))
                .put("tunnel_id", remote.tunnelId).put("require_stream_control", false), "local_forward",
                onSuccess = { reply ->
                    val response = reply.getJSONObject("data")
                    val id = response.getString("id")
                    require(id.isNotBlank()) { "Centeral returned an empty forward identity." }
                    val forward = BuiltInForward(id, response.optString("session_id"), remote.name,
                        response.optString("host"), response.optInt("port"))
                    returned = forward
                    // Persist exact returned identity even if a later generation/shape check fails.
                    journal.remember(binding.accountId, TunnelCleanup(forward = forward))
                })
            val forward = checkNotNull(returned)
            require(forward.id.isNotBlank() && forward.sessionId.isNotBlank() &&
                forward.host == "127.0.0.1" && forward.port in 1..65535) { "Centeral returned an invalid local endpoint." }
            check(stillCurrent()) { "The account session changed while opening the forward." }
            liveForwards[forward.id] = forward
            return forward
        } catch (failure: Throwable) {
            returned?.let { forward -> runCatching { close(forward) }.exceptionOrNull()?.let(failure::addSuppressed) }
            throw failure
        }
    }

    fun poll(forwards: List<BuiltInForward>): List<BuiltInForward> {
        // A bounded page per tick never blocks the UI or consumes unrelated app events.
        val events = send(operation("poll_events").put("after_sequence", eventSequence).put("limit", 256), "events")
            .getJSONArray("data").objects()
        events.forEach { record ->
            eventSequence = maxOf(eventSequence, record.getLong("sequence"))
            val event = record.getJSONObject("event")
            if (event.optString("type") in setOf("session_requested", "session_changed")) {
                val id = event.optString("id")
                if (liveForwards.values.any { it.sessionId == id }) sessionStatuses[id] = event.optString("status")
            }
        }
        return forwards.map { forward -> forward.copy(status = sessionStatuses[forward.sessionId] ?: forward.status) }
    }

    fun close(forward: BuiltInForward) {
        liveForwards.remove(forward.id)
        sessionStatuses.remove(forward.sessionId)
        retire(TunnelCleanup(forward = forward))
    }

    fun closeOwned() {
        // Preserve the original owner if cleanup fails; a replacement Provider is
        // never used to reopen an old persistent operation.
        val failures = mutableListOf<Throwable>()
        (listOfNotNull(persistent) + retainedPersistent.toList()).distinct().forEach { owner ->
            runCatching { owner.closeOwned() }.onSuccess {
                if (persistent === owner) persistent = null
                retainedPersistent.remove(owner)
            }.onFailure(failures::add)
        }
        val records = liveForwards.values.map { TunnelCleanup(forward = it) } +
            livePublications.values.map { TunnelCleanup(descriptor = it) }
        val deadline = System.nanoTime() + 15_000_000_000L
        records.forEach { record ->
            try {
                check(System.nanoTime() < deadline) { "Tunnel cleanup will continue next time." }
                retire(record, deadline)
                record.forward?.let { liveForwards.remove(it.id) }
                record.descriptor?.let { livePublications.remove(it.tunnelId) }
            } catch (cause: Throwable) {
                failures += cause
            }
        }
        if (failures.isNotEmpty()) throw IllegalStateException("Tunnel cleanup is pending.").also { error ->
            failures.forEach(error::addSuppressed)
        }
    }

    private fun retire(record: TunnelCleanup, deadline: Long = System.nanoTime() + 15_000_000_000L) {
        record.forward?.let { forward ->
            send(operation("close_local_forward").put("forward_id", forward.id), "applied", cleanup = true, missingOk = true, cleanupDeadline = deadline)
        }
        record.descriptor?.let { descriptor ->
            send(operation("remove_tunnel").put("tunnel_id", descriptor.tunnelId), "applied", cleanup = true, missingOk = true, cleanupDeadline = deadline)
            put(descriptor.copy(active = false), cleanup = true, missingOk = true, cleanupDeadline = deadline)
            val groups = send(operation("list_groups"), "groups", cleanup = true, cleanupDeadline = deadline).getJSONArray("data").objects()
            groups.filter { group -> group.optJSONArray("resources")?.objects().orEmpty().any { resource ->
                resource.optString("app_id") == appId && resource.optString("resource_id") == descriptor.resourceId
            } }.forEach { group ->
                try {
                    send(operation("unshare_resource").put("group_id", group.getString("id"))
                        .put("resource_id", descriptor.resourceId), "applied", cleanup = true, cleanupDeadline = deadline)
                } catch (failure: BuiltInTunnelFailure) {
                    if (failure.code != "permission_denied") throw failure
                    warnings += "The service is closed. An inactive catalog entry remains shared because group permissions changed."
                }
            }
        }
        journal.forget(binding.accountId, record)
    }
}

private fun JSONArray.objects(): List<JSONObject> = (0 until length()).map { getJSONObject(it) }
