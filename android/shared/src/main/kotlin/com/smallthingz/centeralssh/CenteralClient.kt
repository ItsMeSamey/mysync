package com.smallthingz.centeralssh

import android.content.ContentResolver
import android.net.Uri
import android.os.Bundle
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.TimeUnit

data class HostRecord(
    val serviceId: String,
    val name: String,
    val accountId: String,
    val deviceId: String,
    val deviceName: String,
    val tunnelId: String,
    val localAccountId: String? = null,
    val terminalProtocol: String? = null,
    /** Local discovery owner, never a value trusted from a remote service record. */
    val providerGeneration: String? = null,
)

data class LocalForward(
    val id: String,
    val host: String,
    val port: Int,
    val accountId: String? = null,
    internal val lifetimeLease: Socket? = null,
    val terminalProtocol: String? = null,
    val providerGeneration: String? = null,
)

data class PublishedService(
    val id: String = UUID.randomUUID().toString().replace("-", ""),
    val name: String,
    val host: String,
    val port: Int,
)

internal class CenteralClient(private val providerCall: (String, String, String?, String?) -> String?) {
    constructor(resolver: ContentResolver) : this({ method, requestJson, expectedAccount, expectedProviderGeneration ->
        val extras = Bundle().apply {
            putString("app_id", APP_ID)
            putString("request", requestJson)
            expectedAccount?.let { putString("expected_account", it) }
            expectedProviderGeneration?.let { putString("expected_provider_generation", it) }
        }
        resolver.call(Uri.parse("content://${BuildConfig.CENTERAL_PROVIDER_PACKAGE}.ipc"), method, null, extras)?.getString("response")
    })

    fun discover(expectedAccount: String? = null): List<HostRecord> {
        val owner = captureOutgoingOwner()
        val account = owner.account
        check(expectedAccount == null || account == expectedAccount) {
            "The Centeral account changed. Refresh remote shells for the current account."
        }
        register(account) { requestForOwner(it, owner) }
        val devices = dataArray(requestForOwner(JSONObject().put("operation", "list_devices"), owner))
        val current = currentDevice(devices).getString("id")
        val resources = dataArray(requestForOwner(JSONObject().put("operation", "list_resources"), owner))
        return (0 until resources.length()).mapNotNull { index ->
            val resource = resources.getJSONObject(index)
            val key = resource.getJSONObject("key")
            if (key.getString("app_id") != APP_ID || resource.getString("kind") != "key_value") return@mapNotNull null
            val response = try {
                requestForOwner(JSONObject().put("operation", "kv_get")
                    .put("resource_id", key.getString("resource_id")).put("key", "service"), owner)
            } catch (failure: ProviderRequestFailure) {
                // Listed resources can be retired or unshared before their records are read.
                if ((failure.code == "not_found" && failure.message == "application resource is not registered or shared") ||
                    (failure.code == "permission_denied" && failure.message == "resource is not owned by or currently shared with this account")) {
                    return@mapNotNull null
                }
                throw failure
            }
            val bytes = response.optJSONArray("data") ?: return@mapNotNull null
            parseHostRecord(bytes, current, account, owner.generation)
        }.distinctBy { Triple(it.accountId, it.deviceId, it.serviceId) }.sortedBy { it.name.lowercase() }
    }

    fun open(host: HostRecord): LocalForward {
        TerminalProtocol.fromAdvertisement(host.terminalProtocol)
        val account = host.localAccountId?.takeIf { it.isNotBlank() }
            ?: error("Refresh remote shells before connecting so the current account can be verified")
        val generation = host.providerGeneration?.takeIf { CAPABILITY.matches(it) }
            ?: error("Refresh remote shells before connecting so the Provider instance can be verified")
        val owner = OutgoingOwner(account, generation)
        register(account) { requestForOwner(it, owner) }
        requireControlledStreams(account) { requestForOwner(it, owner) }
        val target = forwardTarget(host, account)
        val prepared = data(requestForOwner(JSONObject().put("operation", "prepare_controlled_local_forward")
            .put("target", target).put("tunnel_id", host.tunnelId), owner))
        val forwardId = prepared.getString("forward_id")
        var lease: Socket? = null
        var lifetimeConnected = false
        try {
            val sessionId = prepared.getString("session_id")
            val generation = prepared.getString("generation")
            check(listOf(forwardId, sessionId, generation).all { it.isNotBlank() && it.encodeToByteArray().size <= 256 }) {
                "Centeral returned an invalid connection identity"
            }
            val endpoint = prepared.getJSONObject("lease")
            val port = endpoint.getInt("port")
            check(port in 1..65535) { "Centeral returned an invalid lifetime endpoint" }
            val capability = endpoint.getString("capability")
            check(CAPABILITY.matches(capability)) { "Centeral returned an invalid lifetime capability" }
            val budgetMillis = prepared.getLong("admission_timeout_ms")
            check(budgetMillis in 1..20_000) { "Centeral returned an invalid admission deadline" }
            val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(budgetMillis)
            fun remainingMillis(): Int {
                val remaining = deadline - System.nanoTime()
                check(remaining > 0) { "The controlled connection admission timed out" }
                return TimeUnit.NANOSECONDS.toMillis(remaining).coerceIn(1, 20_000).toInt()
            }
            val owned = Socket().also { lease = it }
            owned.connect(InetSocketAddress("127.0.0.1", port), remainingMillis())
            lifetimeConnected = true
            owned.soTimeout = remainingMillis()
            owned.getOutputStream().write(ByteArray(32) { index ->
                capability.substring(index * 2, index * 2 + 2).toInt(16).toByte()
            })
            val input = owned.getInputStream()
            fun readExactly(bytes: ByteArray) {
                var offset = 0
                while (offset < bytes.size) {
                    owned.soTimeout = remainingMillis()
                    val count = input.read(bytes, offset, bytes.size - offset)
                    check(count > 0) { "Centeral closed the connection before admission completed" }
                    offset += count
                }
            }
            val header = ByteArray(4).also(::readExactly)
            val length = java.nio.ByteBuffer.wrap(header).int
            check(length in 1..16_384) { "Centeral returned an invalid lifetime response" }
            val bytes = ByteArray(length).also(::readExactly)
            val ready = JSONObject(bytes.decodeToString())
            if (ready.optString("type") == "failed") {
                throw ProviderRequestFailure(ready.optString("code"),
                    ready.optString("message", "Centeral rejected the controlled connection"))
            }
            check(ready.getString("type") == "ready" && ready.getString("generation") == generation) {
                "Centeral returned a different connection generation"
            }
            val value = ready.getJSONObject("forward")
            check(value.getString("id") == forwardId && value.getString("session_id") == sessionId &&
                value.optBoolean("stream_control_v1")) { "Centeral did not confirm the requested controlled connection" }
            val returnedTarget = value.getJSONObject("target")
            check(value.getString("tunnel_id") == host.tunnelId &&
                returnedTarget.getString("type") == target.getString("type") &&
                returnedTarget.getString("device_id") == host.deviceId &&
                (target.getString("type") != "account_device" ||
                    returnedTarget.getString("public_key") == host.accountId)) {
                "Centeral returned a different shell route"
            }
            val localHost = value.getString("host")
            val localPort = value.getInt("port")
            check(localHost == "127.0.0.1" && localPort in 1..65535) { "Centeral returned an invalid local forward" }
            owned.soTimeout = 0
            return LocalForward(forwardId, localHost, localPort, account, owned, host.terminalProtocol, owner.generation)
        } catch (failure: Exception) {
            val reported = when (failure) {
                is ProviderRequestFailure -> failure
                is IOException -> {
                    val stage = if (lifetimeConnected) "Centeral's lifetime admission failed"
                        else "Could not connect to Centeral's lifetime endpoint"
                    IOException("$stage: ${failure.message ?: failure.javaClass.simpleName}", failure)
                }
                else -> failure
            }
            runCatching { lease?.close() }.exceptionOrNull()?.let(reported::addSuppressed)
            runCatching { closeId(forwardId, owner, allowMissing = true) }.exceptionOrNull()?.let(reported::addSuppressed)
            throw reported
        }
    }

    /** The exact Provider owner and lifetime lease remain owned after data stdin EOF. */
    fun close(forward: LocalForward) {
        var failure: Exception? = null
        try {
            val account = forward.accountId?.takeIf { it.isNotBlank() }
                ?: error("The connection has no recorded Provider account; its local lifetime will be closed")
            val generation = forward.providerGeneration?.takeIf { CAPABILITY.matches(it) }
                ?: error("The connection has no recorded Provider instance; its local lifetime will be closed")
            closeId(forward.id, OutgoingOwner(account, generation))
        } catch (error: Exception) {
            failure = error
        } finally {
            try { forward.lifetimeLease?.close() } catch (error: Exception) {
                if (failure == null) failure = error else failure.addSuppressed(error)
            }
        }
        failure?.let { throw it }
    }

    fun captureOwner(): ShellOwner {
        val account = captureAccount()
        register(account)
        val device = currentDevice(dataArray(request(JSONObject().put("operation", "list_devices"), account)))
        return ShellOwner(account, device.getString("id"))
    }

    fun validateOwner(owner: ShellOwner) {
        val sequence = PublicationRequests(owner) { true }
        validateOwner(owner, sequence::send)
    }

    private fun validateOwner(owner: ShellOwner, send: (JSONObject) -> JSONObject): JSONObject {
        require(owner.accountId.isNotBlank() && owner.deviceId.isNotBlank()) { "The saved shell has no complete account identity" }
        val identity = data(send(JSONObject().put("operation", "get_identity")))
        check(identity.getString("public_key") == owner.accountId) { "The Provider account changed" }
        val device = currentDevice(dataArray(send(JSONObject().put("operation", "list_devices"))))
        check(device.getString("id") == owner.deviceId) { "The Provider device changed; review the saved shell's device identity" }
        return device
    }

    /** Existing own record and tunnel prove legacy continuity; absence never authorizes adoption. */
    fun resolveLegacyOwner(service: SavedShell): ShellOwner? {
        val owner = captureOwner()
        val resource = resourceId(owner, service.id)
        val resources = dataArray(request(JSONObject().put("operation", "list_resources"), owner.accountId))
        if (!(0 until resources.length()).any {
                val value = resources.getJSONObject(it)
                val key = value.getJSONObject("key")
                key.getString("app_id") == APP_ID && key.getString("resource_id") == resource &&
                    value.getString("kind") == "key_value"
            }) return null
        val bytes = request(JSONObject().put("operation", "kv_get").put("resource_id", resource)
            .put("key", "service"), owner.accountId).optJSONArray("data") ?: return null
        val record = runCatching { decodeRecord(bytes) }.getOrNull() ?: return null
        if (!recordMatches(record, service.id, owner)) return null
        val tunnels = dataArray(request(JSONObject().put("operation", "list_tunnels"), owner.accountId))
        if (!(0 until tunnels.length()).any { tunnels.getJSONObject(it).getString("id") == service.id }) return null
        return owner
    }

    /** Prepare an immutable retirement record before any controlled registration can be created. */
    fun preparePublication(service: PublishedService, owner: ShellOwner, endpoint: ControlledHostEndpoint): ControlledPublication {
        require(service.host == "127.0.0.1" && service.port == endpoint.port) { "Invalid controlled shell endpoint" }
        val sequence = PublicationRequests(owner) { true }
        val device = validateOwner(owner, sequence::send)
        val resource = resourceId(owner, service.id)
        val record = JSONObject().put("service_id", service.id).put("name", service.name)
            .put("account_id", owner.accountId).put("device_id", owner.deviceId)
            .put("device_name", device.getString("name")).put("tunnel_id", service.id)
            .put("active", true).put("updated_at", System.currentTimeMillis()).put("group_ids", JSONArray())
        return ControlledPublication(service, owner, endpoint, resource, record.toString())
    }

    fun publish(service: PublishedService, owner: ShellOwner, endpoint: ControlledHostEndpoint) =
        publish(preparePublication(service, owner, endpoint))

    /** Reuse the live listener; a stable, confirmed Provider generation needs no writes. */
    fun reconcile(publication: ControlledPublication, stillCurrent: () -> Boolean = { true }) {
        val observed = PublicationRequests(publication.owner, stillCurrent)
        validateOwner(publication.owner, observed::send)
        if (publication.confirmedProviderGeneration == observed.generation) return
        publish(publication, stillCurrent)
    }

    fun publish(publication: ControlledPublication, stillCurrent: () -> Boolean = { true }) {
        val service = publication.service
        val owner = publication.owner
        // Keep the exact retirement record even when a response is lost or a generation changes.
        publication.confirmedProviderGeneration = null
        val sequence = PublicationRequests(owner, stillCurrent)
        validateOwner(owner, sequence::send)
        register(owner.accountId, sequence::send)
        requireControlledStreams(owner.accountId, sequence::send)
        val tunnel = data(sequence.send(JSONObject()
            .put("operation", "register_tunnel").put("id", service.id).put("display_name", service.name)
            .put("transport", "tcp").put("host", service.host).put("port", service.port)
            .put("control_capability", publication.endpoint.capability)))
        if (tunnel.optString("endpoint_protocol") != "controlled_stream_v1") {
            val failure = IllegalStateException("Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support controlled shell cleanup before exposing this shell")
            runCatching { retire(publication) }.exceptionOrNull()?.let(failure::addSuppressed)
            throw failure
        }
        sequence.send(JSONObject().put("operation", "register_resource").put("id", publication.resourceId)
            .put("display_name", service.name).put("kind", "key_value").put("metadata",
                JSONObject().put("centeralssh.kind", "host").put("centeralssh.device_id", owner.deviceId)))
        putRecord(publication.resourceId, JSONObject(publication.recordJson), owner.accountId, sequence::send)
        check(stillCurrent()) { "Shell publication was superseded" }
        publication.confirmedProviderGeneration = checkNotNull(sequence.generation)
    }

    /** Metadata comes from the native request's authenticated endpoint, never from a later global read. */
    private inner class PublicationRequests(
        private val owner: ShellOwner,
        private val stillCurrent: () -> Boolean,
    ) {
        var generation: String? = null
            private set

        fun send(value: JSONObject): JSONObject {
            check(stillCurrent()) { "Shell publication was superseded" }
            val captured = generation
            val response = if (captured == null) request(value, owner.accountId)
                else requestForOwner(value, OutgoingOwner(owner.accountId, captured))
            check(stillCurrent()) { "Shell publication was superseded" }
            if (captured == null) {
                generation = (response.opt("provider_generation") as? String)?.takeIf { CAPABILITY.matches(it) }
                    ?: error("Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support verified shell publication recovery, then retry")
            }
            return response
        }
    }

    /** Capability matching and inactive record publication are one Provider operation. */
    fun retire(publication: ControlledPublication) {
        val record = JSONObject(publication.recordJson).put("active", false).put("updated_at", System.currentTimeMillis())
        val bytes = JSONArray().apply { record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) } }
        request(JSONObject().put("operation", "remove_controlled_tunnel")
            .put("tunnel_id", publication.service.id)
            .put("control_capability", publication.endpoint.capability)
            .put("retirement", JSONObject().put("resource_id", publication.resourceId)
                .put("key", "service").put("value", bytes)), publication.owner.accountId)
    }

    fun unpublish(id: String, owner: ShellOwner) {
        val sequence = PublicationRequests(owner) { true }
        validateOwner(owner, sequence::send)
        register(owner.accountId, sequence::send)
        val resource = resourceId(owner, id)
        val resources = dataArray(sequence.send(JSONObject().put("operation", "list_resources")))
        val present = (0 until resources.length()).any {
            val key = resources.getJSONObject(it).getJSONObject("key")
            key.getString("app_id") == APP_ID && key.getString("resource_id") == resource
        }
        if (present) {
            val bytes = sequence.send(JSONObject().put("operation", "kv_get").put("resource_id", resource)
                .put("key", "service")).optJSONArray("data")
            if (bytes != null) {
                val record = decodeRecord(bytes)
                check(recordMatches(record, id, owner)) { "The saved shell record belongs to a different account or device" }
                putRecord(resource, record.put("active", false).put("updated_at", System.currentTimeMillis()),
                    owner.accountId, sequence::send)
            }
        }
        val tunnels = dataArray(sequence.send(JSONObject().put("operation", "list_tunnels")))
        if ((0 until tunnels.length()).any { tunnels.getJSONObject(it).getString("id") == id }) {
            sequence.send(JSONObject().put("operation", "remove_tunnel").put("tunnel_id", id))
        }
    }

    private fun captureAccount(): String {
        val identity = data(request(JSONObject().put("operation", "get_identity"), null))
        val account = identity.getString("public_key")
        check(account.isNotBlank()) { "Centeral has no current account" }
        check(data(request(JSONObject().put("operation", "get_identity"), account)).getString("public_key") == account) {
            "The Provider account changed"
        }
        return account
    }

    private fun requireControlledStreams(account: String, send: (JSONObject) -> JSONObject = { request(it, account) }) {
        val response = send(JSONObject().put("operation", "get_stream_control_version"))
        check(response.getString("result") == "stream_control_version" && data(response).getInt("version") == 1) {
            "Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support controlled shell cleanup"
        }
    }

    private fun register(account: String, send: (JSONObject) -> JSONObject = { request(it, account) }) {
        send(JSONObject().put("operation", "register_app").put("display_name", BuildConfig.APP_DISPLAY_NAME).put("protocols", JSONArray()))
    }

    private data class OutgoingOwner(val account: String, val generation: String)

    private fun captureOutgoingOwner(): OutgoingOwner {
        // Capture both fields from one authenticated response before registration or any forward effect.
        val response = request(JSONObject().put("operation", "get_identity"), null)
        val account = data(response).getString("public_key")
        check(account.isNotBlank()) { "Centeral has no account" }
        val generation = (response.opt("provider_generation") as? String)?.takeIf { CAPABILITY.matches(it) }
            ?: error("Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support Provider-instance requests, then refresh remote shells")
        return OutgoingOwner(account, generation)
    }

    private fun requestForOwner(value: JSONObject, owner: OutgoingOwner, allowMissing: Boolean = false): JSONObject =
        request(value, owner.account, allowMissing = allowMissing, expectedProviderGeneration = owner.generation)

    private fun closeId(id: String, owner: OutgoingOwner, allowMissing: Boolean = false) {
        requestForOwner(JSONObject().put("operation", "close_local_forward").put("forward_id", id), owner, allowMissing)
    }

    private fun putRecord(resource: String, record: JSONObject, account: String,
        send: (JSONObject) -> JSONObject = { request(it, account) }) {
        val bytes = JSONArray().apply { record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) } }
        send(JSONObject().put("operation", "kv_put").put("resource_id", resource).put("key", "service").put("value", bytes))
    }

    private fun request(value: JSONObject, expectedAccount: String?, allowMissing: Boolean = false,
        expectedProviderGeneration: String? = null): JSONObject {
        check(expectedProviderGeneration == null || expectedAccount != null) { "A Provider instance requires its recorded account" }
        val method = when {
            expectedProviderGeneration != null -> "request_for_owner"
            expectedAccount != null -> "request_for_account"
            else -> "request"
        }
        val updateMessage = if (expectedProviderGeneration != null)
            "Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support Provider-instance requests, then refresh remote shells"
        else "Update ${BuildConfig.CENTERAL_PROVIDER_NAME} to support account-scoped requests, then retry"
        val result = try {
            providerCall(method, value.toString(), expectedAccount, expectedProviderGeneration)
        } catch (failure: IllegalArgumentException) {
            if (expectedAccount != null && failure.message == "unknown Centeral IPC method") {
                throw IllegalStateException(updateMessage, failure)
            }
            throw failure
        } ?: error(if (expectedAccount == null) "Centeral did not return a response"
            else updateMessage)
        val response = JSONObject(result)
        if (response.getString("result") == "error") {
            val failure = response.optJSONObject("data")
            val code = failure?.optString("code").orEmpty()
            if (!allowMissing || code != "not_found") {
                throw ProviderRequestFailure(code, failure?.optString("message") ?: "Centeral rejected the request")
            }
        } else if (expectedProviderGeneration != null) {
            check(response.opt("provider_generation") == expectedProviderGeneration) {
                "The Provider instance changed or did not confirm ownership. Refresh remote shells before retrying."
            }
        }
        return response
    }

    private fun currentDevice(devices: JSONArray): JSONObject = (0 until devices.length())
        .map { devices.getJSONObject(it) }.firstOrNull { it.optBoolean("current") }
        ?: error("Centeral has no current device")
    private fun resourceId(owner: ShellOwner, id: String) = "hosts/" + owner.deviceId + "/" + id
    private fun decodeRecord(bytes: JSONArray) =
        JSONObject(ByteArray(bytes.length()) { bytes.getInt(it).toByte() }.decodeToString())
    private fun recordMatches(record: JSONObject, id: String, owner: ShellOwner) =
        record.optString("service_id") == id && record.optString("tunnel_id") == id &&
            record.optString("account_id") == owner.accountId && record.optString("device_id") == owner.deviceId

    private fun data(response: JSONObject): JSONObject = response.getJSONObject("data")
    private fun dataArray(response: JSONObject): JSONArray = response.getJSONArray("data")

    companion object {
        const val APP_ID = BuildConfig.APPLICATION_ID
        private val CAPABILITY = Regex("[0-9a-f]{64}")

        internal fun forwardTarget(host: HostRecord, localAccount: String): JSONObject =
            if (host.accountId == localAccount) {
                JSONObject().put("type", "device").put("device_id", host.deviceId)
            } else {
                JSONObject().put("type", "account_device").put("public_key", host.accountId)
                    .put("device_id", host.deviceId)
            }

        internal fun parseHostRecord(bytes: JSONArray, currentDevice: String?, localAccount: String? = null,
            providerGeneration: String? = null): HostRecord? = try {
            val value = JSONObject(ByteArray(bytes.length()) { bytes.getInt(it).toByte() }.decodeToString())
            if (!value.optBoolean("active") || value.getString("device_id") == currentDevice) null
            else HostRecord(
                value.getString("service_id"), value.getString("name"), value.getString("account_id"),
                value.getString("device_id"), value.getString("device_name"), value.getString("tunnel_id"), localAccount,
                value.opt("terminal_protocol").let { protocol ->
                    when (protocol) {
                        null, JSONObject.NULL -> null
                        is String -> protocol
                        else -> "<invalid>"
                    }
                },
                providerGeneration,
            )
        } catch (_: org.json.JSONException) { null }
    }
}

internal class ProviderRequestFailure(val code: String, message: String) : IllegalStateException(message)

/** Exact process-owned registration; capabilities and retirement records are never saved. */
internal class ControlledPublication(
    val service: PublishedService,
    val owner: ShellOwner,
    val endpoint: ControlledHostEndpoint,
    val resourceId: String,
    val recordJson: String,
) {
    // Worker-owned confirmation only; this is never durable configuration.
    var confirmedProviderGeneration: String? = null
}
