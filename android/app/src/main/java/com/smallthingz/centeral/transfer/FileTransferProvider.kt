package com.smallthingz.centeral.transfer

import android.content.Context
import android.os.Looper
import com.smallthingz.centeral.BuildConfig
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import java.util.Base64
import org.json.JSONArray
import org.json.JSONObject

internal data class TransferOwner(val accountId: String, val accountGeneration: Long, val providerGeneration: String)
internal data class TransferPeer(val sessionId: String, val accountId: String, val deviceId: String, val initiatedLocally: Boolean)
internal data class TransferRecipient(val accountId: String, val deviceId: String) {
    init { require(listOf(accountId, deviceId).all { Regex("[0-9a-f]{64}").matches(it) }) }
    fun target(localAccount: String): JSONObject = if (accountId == localAccount) {
        JSONObject().put("type", "device").put("device_id", deviceId)
    } else JSONObject().put("type", "account_device").put("public_key", accountId).put("device_id", deviceId)
}

internal class TransferEventRecord(private val record: JSONObject, private val compact: Boolean = false) {
    val sequence: Long get() = record.transferLong("sequence")

    fun event(): JSONObject {
        if (!compact) return record.getJSONObject("event")
        val item = record.getJSONObject("item")
        check(item.length() == 1) { "Invalid compact transfer event" }
        if (!item.has("session_data")) return item.getJSONObject("event").also {
            check(it.optString("type") != "session_data") { "Invalid compact transfer event" }
        }
        val data = item.getJSONObject("session_data")
        return JSONObject().put("type", "session_data")
            .put("session_id", data.opt("session_id")).put("payload", data.opt("payload"))
    }

    fun payload(event: JSONObject): ByteArray {
        if (compact) {
            val text = event.transferString("payload")
            require(text.length <= 4 * ((MAX_TRANSFER_FRAME + 2) / 3) && text.length % 4 == 0)
            return Base64.getDecoder().decode(text).also { require(it.size <= MAX_TRANSFER_FRAME) }
        }
        val data = event.getJSONArray("payload")
        require(data.length() <= MAX_TRANSFER_FRAME)
        return ByteArray(data.length()) { index ->
            val number = data.get(index)
            require(number is Int && number in 0..255)
            number.toByte()
        }
    }
}

internal fun transferEventRecords(response: JSONObject, expectedGeneration: String): List<TransferEventRecord> {
    check(response.transferString("provider_generation") == expectedGeneration) { "Transfer Provider changed" }
    val compact = when (response.optString("result")) {
        "events" -> false
        "events_compact_v1" -> true
        else -> error("Unexpected Provider response for file transfer")
    }
    val rows = response.getJSONArray("data")
    require(rows.length() <= 32)
    return List(rows.length()) { TransferEventRecord(rows.getJSONObject(it), compact) }
}

internal interface TransferTransport {
    val owner: TransferOwner
    val appId: String
    fun register()
    fun open(recipient: TransferRecipient, offer: TransferOffer): String
    // Defaults fail closed for older test doubles; production never falls back to OpenSession.
    fun localDeviceId(): String = error("The Provider cannot identify the current transfer device")
    // Genuine generation-bound authority for final one-shot local cleanup.
    fun verifyCurrentOwner(): Boolean = false
    fun openOperation(intent: TransferOperationIntent): JSONObject = error("Durable file-session admission is unavailable")
    fun sessionOperation(operation: TransferOperationId): JSONObject? = error("Durable file-session lookup is unavailable")
    fun retireOperations(namespace: String, through: Long): Unit = error("Durable file-session retirement is unavailable")
    fun peer(sessionId: String): TransferPeer
    fun automaticPeer(sessionId: String, binding: TransferBinding): String = error("Automatic receiver identity unavailable")
    fun automaticSessionTerminal(sessionId: String, binding: TransferBinding): Boolean = false
    fun automaticRecoveryDevice(binding: TransferBinding, attempts: List<AutomaticReceiveAttempt>): String =
        error("Automatic recovery identity unavailable")
    fun accept(sessionId: String)
    fun reject(sessionId: String)
    fun close(sessionId: String)
    fun write(sessionId: String, frame: TransferFrame)
    fun writeObservedChunk(sessionId: String, frame: TransferFrame.Chunk, aggregate: SenderAggregate) {
        aggregate.invalidate() // Older transports do not expose the encode/local-call split.
        write(sessionId, frame)
    }
    fun events(after: Long): List<TransferEventRecord>
    fun connectedRecipients(): List<TransferRecipient>
}

/** Exact provider request/response boundary; only this production helper reads the recovery roster/session. */
internal class AutomaticReceiveWire(private val owner: TransferOwner, private val appId: String,
    private val request: (JSONObject) -> JSONObject) {
    private fun expect(response: JSONObject, kind: String): JSONObject = response.also {
        check(it.optString("result") == kind) { "Unexpected Provider response for file transfer" }
    }

    fun session(sessionId: String, binding: TransferBinding): JSONObject {
        val data = expect(request(JSONObject().put("operation", "get_session").put("session_id", sessionId)),
            "session").getJSONObject("data")
        check(data.transferString("id") == sessionId && data.transferString("owner_app") == appId &&
            data.transferString("protocol") == TRANSFER_PROTOCOL && data.transferString("transport") == "reliable_stream")
        check(TransferOffer.fromMetadata(data.getJSONObject("metadata")) == binding.offer)
        return data
    }

    fun peerForAdmission(sessionId: String, binding: TransferBinding): String {
        check(binding.appId == appId && binding.localAccount == owner.accountId && binding.peerAccount == owner.accountId)
        check(session(sessionId, binding).transferString("status") == "requested")
        val actual = peer(sessionId)
        check(!actual.initiatedLocally && actual.accountId == binding.peerAccount && actual.deviceId == binding.peerDevice)
        return rosterDevice(binding)
    }

    private fun rosterDevice(binding: TransferBinding): String {
        check(binding.appId == appId && binding.localAccount == owner.accountId && binding.peerAccount == owner.accountId)
        val devices = expect(request(JSONObject().put("operation", "list_devices")), "devices").getJSONArray("data")
        val rows = (0 until devices.length()).map(devices::getJSONObject)
        require(rows.map { it.transferString("id") }.toSet().size == rows.size)
        rows.forEach { require(it.get("current") is Boolean && it.get("revoked") is Boolean) }
        val local = rows.single { it.getBoolean("current") && !it.getBoolean("revoked") }.transferString("id")
        check(rows.single { it.transferString("id") == binding.peerDevice }.let { !it.getBoolean("current") && !it.getBoolean("revoked") })
        require(Regex("[0-9a-f]{64}").matches(local) && local != binding.peerDevice)
        return local
    }

    fun recoveryDevice(binding: TransferBinding, attempts: List<AutomaticReceiveAttempt>): String {
        check(attempts.isNotEmpty())
        val device = rosterDevice(binding)
        attempts.forEach { previous ->
            // Current generation must explicitly prove a terminal original. A
            // retired generation can have no remaining record in the new owner;
            // only an exact application-scoped not_found proves there is no such
            // current session. It does NOT prove the remote sender was settled.
            val present = try { session(previous.session, binding) }
                catch (failure: TransferProviderFailure) {
                    if (failure.code == "not_found" && previous.provider != owner.providerGeneration) null
                    else throw failure
                }
            if (present != null) {
                check(present.transferString("status") in setOf("closed", "rejected"))
                val actual = peer(previous.session)
                check(!actual.initiatedLocally && actual.accountId == binding.peerAccount && actual.deviceId == binding.peerDevice)
            }
        }
        check(rosterDevice(binding) == device)
        return device
    }

    fun peer(sessionId: String): TransferPeer {
        val data = expect(request(JSONObject().put("operation", "get_session_peer").put("session_id", sessionId)),
            "session_peer").getJSONObject("data")
        check(data.transferString("session_id") == sessionId)
        val initiated = data.get("initiated_by_local")
        require(initiated is Boolean)
        return TransferPeer(sessionId, data.transferString("account_public_key"), data.transferString("device_id"), initiated)
            .also { require(listOf(it.accountId, it.deviceId).all { id -> Regex("[0-9a-f]{64}").matches(id) }) }
    }

}

/** No Binder exemption: this internal module uses the ordinary generation-bound JNI API. */
internal class FileTransferProvider private constructor(private val context: Context, override val owner: TransferOwner) : TransferTransport {
    override val appId: String = applicationId()

    fun request(value: JSONObject): JSONObject = requestOwned {
        RustBridge.nativeRequestForOwner(appId, value.toString(), owner.accountId, owner.providerGeneration)
    }

    private fun requestOwned(action: () -> String): JSONObject {
        check(Looper.myLooper() != Looper.getMainLooper()) { "Transfer I/O must run off the UI thread" }
        val accountOwner = ProcessAccountOperations.get(context)
        val raw = accountOwner.executeBuiltin(
            eligible = { state -> state.accountGeneration == owner.accountGeneration &&
                state.identity?.let { it.authenticated && it.publicId == owner.accountId } == true },
            action = action,
        )
        return checkedResponse(raw)
    }

    override fun register() {
        val app = expect(request(JSONObject().put("operation", "register_app").put("display_name", "Centeral file transfers")
            .put("protocols", JSONArray().put(TRANSFER_PROTOCOL))), "app").getJSONObject("data")
        check(app.transferString("id") == appId)
        val protocols = app.getJSONArray("protocols")
        check((0 until protocols.length()).any { protocols.optString(it) == TRANSFER_PROTOCOL })
    }

    override fun open(recipient: TransferRecipient, offer: TransferOffer): String {
        error("Legacy file-session admission is disabled")
    }

    override fun verifyCurrentOwner(): Boolean = try {
        val response = expect(request(JSONObject().put("operation", "get_identity")), "identity")
        response.getJSONObject("data").transferString("public_key") == owner.accountId &&
            response.transferString("provider_generation") == owner.providerGeneration
    } catch (_: Exception) { false }

    override fun localDeviceId(): String {
        val devices = expect(request(JSONObject().put("operation", "list_devices")), "devices").getJSONArray("data")
        val current = (0 until devices.length()).map(devices::getJSONObject).filter {
            require(it.get("current") is Boolean && it.get("revoked") is Boolean)
            it.getBoolean("current") && !it.getBoolean("revoked")
        }.single()
        return current.transferString("id").also { require(Regex("[0-9a-f]{64}").matches(it)) }
    }

    private val automaticWire = AutomaticReceiveWire(owner, appId, ::request)

    override fun automaticPeer(sessionId: String, binding: TransferBinding): String =
        automaticWire.peerForAdmission(sessionId, binding)

    override fun automaticRecoveryDevice(binding: TransferBinding, attempts: List<AutomaticReceiveAttempt>): String =
        automaticWire.recoveryDevice(binding, attempts)

    // Missing history or a different session is not proof of retirement.
    override fun automaticSessionTerminal(sessionId: String, binding: TransferBinding): Boolean =
        automaticWire.session(sessionId, binding).transferString("status") in setOf("closed", "rejected")

    override fun openOperation(intent: TransferOperationIntent): JSONObject {
        val value = intent.request().put("operation", "open_session_idempotent").put("operation_id", intent.id.json())
        return expect(request(value), "session").getJSONObject("data")
    }

    override fun sessionOperation(operation: TransferOperationId): JSONObject? {
        val response = expect(request(JSONObject().put("operation", "get_session_operation")
            .put("operation_id", operation.json())), "session_operation")
        check(response.has("data"))
        return if (response.isNull("data")) null else response.getJSONObject("data")
    }

    override fun retireOperations(namespace: String, through: Long) {
        TransferOperationId(namespace, through)
        expect(request(JSONObject().put("operation", "retire_session_operations_through")
            .put("namespace", namespace).put("through", through)), "applied")
    }

    override fun peer(sessionId: String): TransferPeer = automaticWire.peer(sessionId)

    override fun accept(sessionId: String) = sessionOperation("accept_session", sessionId)
    override fun reject(sessionId: String) = sessionOperation("reject_session", sessionId)
    override fun close(sessionId: String) = sessionOperation("close_session", sessionId)
    private fun sessionOperation(operation: String, sessionId: String) {
        expect(request(JSONObject().put("operation", operation).put("session_id", sessionId)), "applied")
    }

    override fun write(sessionId: String, frame: TransferFrame) {
        writeFrame(sessionId, frame) { session, bytes ->
            requestOwned {
                RustBridge.nativeSessionWriteForOwner(appId, session, bytes, owner.accountId, owner.providerGeneration)
            }
        }
    }

    override fun writeObservedChunk(sessionId: String, frame: TransferFrame.Chunk, aggregate: SenderAggregate) {
        writeObservedChunkFrame(sessionId, frame, aggregate) { session, bytes ->
            requestOwned {
                RustBridge.nativeSessionWriteForOwner(appId, session, bytes, owner.accountId, owner.providerGeneration)
            }
        }
    }

    override fun events(after: Long): List<TransferEventRecord> {
        val response = request(JSONObject().put("operation", "wait_events").put("after_sequence", after)
            .put("limit", 32).put("timeout_ms", 250).put("files_compact_events_v1", true))
        return transferEventRecords(response, owner.providerGeneration)
    }

    override fun connectedRecipients(): List<TransferRecipient> {
        val data = expect(request(JSONObject().put("operation", "get_connection_metrics")),
            "connection_metrics").getJSONArray("data")
        return (0 until data.length()).map { index ->
            val record = data.getJSONObject(index)
            TransferRecipient(record.transferString("account_public_key"), record.transferString("device_id"))
        }.distinct()
    }

    companion object {
        internal fun writeFrame(sessionId: String, frame: TransferFrame,
            send: (String, ByteArray) -> JSONObject) {
            // A failure may follow delivery. Preserve it without JSON fallback or replay.
            expect(send(sessionId, frame.encode()), "applied")
        }

        internal fun writeObservedChunkFrame(sessionId: String, frame: TransferFrame.Chunk,
            aggregate: SenderAggregate, send: (String, ByteArray) -> JSONObject) {
            val bytes = aggregate.measure(SenderStage.FrameEncode) { frame.encode() }
            aggregate.measure(SenderStage.LocalWriteCall) { expect(send(sessionId, bytes), "applied") }
        }

        fun applicationId(): String = "com.smallthingz.centeral.files" +
            if (BuildConfig.APPLICATION_ID.endsWith(".qa")) ".qa" else ""

        fun capture(context: Context, expectedAccount: String, expectedGeneration: Long): FileTransferProvider {
            check(Looper.myLooper() != Looper.getMainLooper())
            val app = context.applicationContext
            RustBridge.initialize(app)
            require(Regex("[0-9a-f]{64}").matches(expectedAccount) && expectedGeneration >= 0)
            val raw = ProcessAccountOperations.get(app).executeBuiltin(
                eligible = { state -> state.accountGeneration == expectedGeneration &&
                    state.identity?.let { it.authenticated && it.publicId == expectedAccount } == true },
                action = { RustBridge.nativeRequestForAccount(applicationId(),
                    JSONObject().put("operation", "get_identity").toString(), expectedAccount) },
            )
            val response = expect(checkedResponse(raw), "identity")
            check(response.getJSONObject("data").transferString("public_key") == expectedAccount)
            val providerGeneration = response.transferString("provider_generation")
            check(providerGeneration.isNotBlank())
            return FileTransferProvider(app, TransferOwner(expectedAccount, expectedGeneration, providerGeneration))
        }

        internal fun checkedResponse(raw: String): JSONObject {
            val response = JSONObject(raw)
            if (response.optString("result") == "error" || response.optString("response") == "error") {
                val code = response.optJSONObject("data")?.optString("code").orEmpty()
                // Never include arbitrary response payloads in a user-facing error.
                throw TransferProviderFailure(code.takeIf { Regex("[a-z_]{1,64}").matches(it) } ?: "unknown")
            }
            return response
        }
        private fun expect(response: JSONObject, kind: String): JSONObject = response.also {
            check(it.optString("result") == kind) { "Unexpected Provider response for file transfer" }
        }
    }
}
