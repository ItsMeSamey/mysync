package com.smallthingz.centeral.managedsync

import android.os.Looper
import com.smallthingz.centeral.RustBridge
import org.json.JSONArray
import org.json.JSONObject

/** Durable correlation only. Constructing a receipt never grants a native capability. */
internal data class ManagedCycleReceipt(
    val appId: String,
    val operationId: ManagedSyncOperationId,
    val account: String,
    val approvalRevision: Long,
    val selectedMode: ManagedSyncMode,
    val attachmentId: String,
    val providerInstance: String,
    val nonce: String,
) {
    init {
        require(appId.isNotEmpty() && appId.toByteArray(Charsets.UTF_8).size <= 1024)
        require(hex(account, 64) && approvalRevision >= 0 && hex(attachmentId, 32) &&
            hex(providerInstance, 32) && hex(nonce, 32))
    }
    fun toJson() = JSONObject().put("app_id", appId).put("operation_id", operationId.toJson())
        .put("account", account).put("approval_revision", approvalRevision).put("selected_mode", selectedMode.wire).put("attachment_id", attachmentId)
        .put("provider_instance", providerInstance).put("nonce", nonce)
    companion object {
        fun fromJson(value: JSONObject): ManagedCycleReceipt {
            value.exact("app_id", "operation_id", "account", "approval_revision", "selected_mode", "attachment_id", "provider_instance", "nonce")
            return ManagedCycleReceipt(value.text("app_id"), ManagedSyncOperationId.fromJson(value.getJSONObject("operation_id")),
                value.text("account"), value.nonnegativeLong("approval_revision"), ManagedSyncMode.parse(value.text("selected_mode")), value.text("attachment_id"),
                value.text("provider_instance"), value.text("nonce"))
        }
    }
}
internal data class ManagedNativeBinding(val account: String, val accountGeneration: Long,
    val providerGeneration: String, val nonce: String) {
    init { require(hex(account, 64) && accountGeneration >= 0 && hex(providerGeneration, 64) && hex(nonce, 32)) }
    fun toJson() = JSONObject().put("account", account).put("account_generation", accountGeneration)
        .put("provider_generation", providerGeneration).put("nonce", nonce)
}
/** Fresh recovery correlation, not data execution or approval authority. */
internal data class ManagedRecoveryBinding(val approval: ManagedSyncRequestRecord,
    val providerInstance: String, val receipt: ManagedCycleReceipt)
/** Exact native finish and acknowledgement history, never execution authority. */
internal data class ManagedCycleCompletion(val receipt: ManagedCycleReceipt, val acknowledged: Boolean) {
    companion object {
        fun fromJson(value: JSONObject): ManagedCycleCompletion {
            value.exact("receipt", "acknowledged")
            val acknowledged = value.get("acknowledged")
            require(acknowledged is Boolean)
            return ManagedCycleCompletion(ManagedCycleReceipt.fromJson(value.getJSONObject("receipt")), acknowledged)
        }
    }
}
internal data class ManagedPageCursor(val appId: String, val namespace: String, val sequence: Long) {
    init { require(appId.isNotEmpty() && appId.toByteArray(Charsets.UTF_8).size <= 1024 && hex(namespace, 32) && sequence > 0) }
    fun toJson() = JSONObject().put("app_id", appId).put("namespace", namespace).put("sequence", sequence)
}
internal interface ManagedNativeCalls {
    fun open(binding: String): String
    fun invoke(invocation: String): String
    fun peer(invocation: String): String = error("Device report JNI is unavailable")
}
private object ManagedJniCalls : ManagedNativeCalls {
    override fun open(binding: String) = RustBridge.nativeManagedSyncOpen(binding)
    override fun invoke(invocation: String) = RustBridge.nativeManagedSyncInvoke(invocation)
    override fun peer(invocation: String) = RustBridge.nativeManagedSyncPeer(invocation)
}
internal class ManagedOpenUncertain(val owner: NativeManagedSync, cause: Throwable) :
    IllegalStateException("Managed owner open outcome is unknown; reconcile this exact owner", cause)
internal class ManagedCommandUncertain(val owner: NativeManagedSync, cause: Throwable) :
    IllegalStateException("Managed command outcome is unknown; reconcile the retained command", cause)
internal class ManagedCommandRejected(message: String) : IllegalStateException(message)
internal class ManagedCommandReceipt internal constructor(val sequence: Long, val command: String,
    val successful: Boolean, val error: String?, private val serializedData: String?) {
    fun data(): JSONObject = checkNotNull(serializedData) { "Managed command did not succeed" }.let(::JSONObject)
}

/** One process-owned serialized bridge. Retain it across Activity recreation.
 * Commands are never automatically replayed after an unknown JNI outcome. The explicit
 * reconcile method repeats the exact sequence/action against the native cached receipt.
 * After process/Provider replacement, use the durable cycle receipt recovery flow instead.
 */
internal class NativeManagedSync private constructor(val binding: ManagedNativeBinding, private val calls: ManagedNativeCalls) {
    private var instance: String? = null
    @Volatile private var reports: NativeManagedPeerReports? = null
    private var nextSequence = 1L
    private var pending: String? = null
    private var completed: ManagedCommandReceipt? = null
    private var released = false
    companion object {
        fun open(binding: ManagedNativeBinding, calls: ManagedNativeCalls = ManagedJniCalls): NativeManagedSync {
            offMain()
            val owner = NativeManagedSync(binding, calls)
            try { owner.reconcileOpen(); return owner } catch (failure: Throwable) { throw ManagedOpenUncertain(owner, failure) }
        }
    }
    @Synchronized fun reconcileOpen() {
        offMain(); check(instance == null && pending == null && !released)
        val response = JSONObject(calls.open(binding.toJson().toString()))
        verifyBinding(response.getJSONObject("binding"))
        check(!response.getBoolean("closed")) { "Managed owner admission is closed" }
        val actual = response.text("provider_instance"); check(hex(actual, 32))
        instance = actual
        reports = NativeManagedPeerReports(binding, actual, calls)
    }
    /** Published at open; never acquires the data-command monitor. */
    fun peerReports(): NativeManagedPeerReports = checkNotNull(reports) { "Managed owner is not open" }
    @Synchronized fun providerInstance(): String = checkNotNull(instance)
    @Synchronized fun hasUncertainCommand(): Boolean = pending != null
    /** Inspect only the retained exact invocation; this never dispatches or changes its sequence. */
    @Synchronized fun pendingCommand(): String? = pending?.let {
        JSONObject(it).getJSONObject("action").getString("command")
    }
    /** Target metadata from the original invocation only; never a new authority or dispatch. */
    @Synchronized fun pendingAttachmentId(): String? = retainedAction()?.let { action ->
        val explicit = if (action.has("attachment_id") && !action.isNull("attachment_id")) action.text("attachment_id") else null
        val expected = if (action.has("expected") && !action.isNull("expected"))
            ManagedSyncRequestRecord.fromJson(action.getJSONObject("expected")).attachmentId else null
        val receipt = if (action.has("receipt") && !action.isNull("receipt"))
            ManagedCycleReceipt.fromJson(action.getJSONObject("receipt")).attachmentId else null
        explicit ?: expected ?: receipt
    }
    @Synchronized fun pendingCycleNonce(): String? = retainedAction()?.let { action ->
        when {
            action.has("cycle_nonce") && !action.isNull("cycle_nonce") -> action.text("cycle_nonce")
            action.has("receipt") && !action.isNull("receipt") ->
                ManagedCycleReceipt.fromJson(action.getJSONObject("receipt")).nonce
            else -> null
        }
    }
    @Synchronized fun pendingExpectedRecord(): ManagedSyncRequestRecord? = retainedAction()?.let { action ->
        if (action.has("expected") && !action.isNull("expected"))
            ManagedSyncRequestRecord.fromJson(action.getJSONObject("expected")) else null
    }
    private fun retainedAction(): JSONObject? = pending?.let { JSONObject(it).getJSONObject("action") }
    /** Retained even if a higher-level typed decoder rejects the returned data. */
    @Synchronized fun lastReceipt(): ManagedCommandReceipt? = completed
    private fun verifyBinding(value: JSONObject) {
        value.exact("account", "account_generation", "provider_generation", "nonce")
        check(value.text("account") == binding.account && value.nonnegativeLong("account_generation") == binding.accountGeneration &&
            value.text("provider_generation") == binding.providerGeneration && value.text("nonce") == binding.nonce) {
            "Managed native owner changed"
        }
    }
    @Synchronized private fun command(action: JSONObject): JSONObject {
        offMain(); check(!released && instance != null && pending == null) { "Reconcile the original managed command first" }
        check(nextSequence > 0 && nextSequence < Long.MAX_VALUE) { "Managed command sequence exhausted" }
        pending = JSONObject().put("binding", binding.toJson()).put("sequence", nextSequence).put("action", action).toString()
        val receipt = dispatchPending()
        if (!receipt.successful) throw ManagedCommandRejected(checkNotNull(receipt.error))
        return receipt.data()
    }
    @Synchronized fun reconcile(): ManagedCommandReceipt {
        offMain(); check(pending != null) { "No uncertain managed command is retained" }
        return dispatchPending()
    }
    private fun dispatchPending(): ManagedCommandReceipt {
        val request = checkNotNull(pending)
        try {
            val response = JSONObject(calls.invoke(request))
            verifyBinding(response.getJSONObject("binding"))
            check(response.text("provider_instance") == instance && response.nonnegativeLong("sequence") == nextSequence)
            val action = JSONObject(request).getJSONObject("action").getString("command")
            val success = response.get("ok").also { require(it is Boolean) } as Boolean
            val data = if (success) response.getJSONObject("data").toString() else null
            val error = if (success) null else response.text("error")
            val receipt = ManagedCommandReceipt(nextSequence, action, success, error, data)
            if (success && action == "release") {
                check(receipt.data().getBoolean("released")); released = true
            }
            completed = receipt
            nextSequence++; pending = null
            return receipt
        } catch (failure: Throwable) {
            throw ManagedCommandUncertain(this, failure)
        }
    }
    private fun expected(record: ManagedSyncRequestRecord): JSONObject {
        check(record.intent.expectedAccount == binding.account)
        return record.toJson()
    }
    fun list(after: ManagedPageCursor? = null, limit: Int = 8): List<ManagedSyncRequestRecord> {
        require(limit in 1..8)
        val rows = command(JSONObject().put("command", "list").put("after", after?.toJson() ?: JSONObject.NULL).put("limit", limit)).getJSONArray("records")
        return (0 until rows.length()).map { ManagedSyncRequestRecord.fromJson(rows.getJSONObject(it)) }
            .also { records -> check(records.size <= limit && records.all { it.intent.expectedAccount == binding.account }) }
    }
    fun approve(record: ManagedSyncRequestRecord, attachmentId: String, mode: ManagedSyncMode): ManagedSyncRequestRecord {
        require(hex(attachmentId, 32))
        return returnedRecord(command(JSONObject().put("command", "approve").put("expected", expected(record))
            .put("attachment_id", attachmentId).put("mode", mode.wire)))
    }
    fun begin(record: ManagedSyncRequestRecord): ManagedCycleReceipt = ManagedCycleReceipt.fromJson(
        command(JSONObject().put("command", "begin").put("expected", expected(record))).getJSONObject("receipt"))
        .also { check(it.account == binding.account && it.providerInstance == instance && it.appId == record.appId &&
            it.operationId == record.operationId && it.approvalRevision == record.revision && it.selectedMode == record.selectedMode &&
            it.attachmentId == record.attachmentId) }
    fun pause(record: ManagedSyncRequestRecord) = recordAction("pause", record)
    fun stop(record: ManagedSyncRequestRecord) = recordAction("stop", record)
    fun decline(record: ManagedSyncRequestRecord) = recordAction("decline", record)
    private fun recordAction(kind: String, record: ManagedSyncRequestRecord) = returnedRecord(
        command(JSONObject().put("command", kind).put("expected", expected(record))))
    fun resume(record: ManagedSyncRequestRecord, mode: ManagedSyncMode) = returnedRecord(
        command(JSONObject().put("command", "resume").put("expected", expected(record)).put("mode", mode.wire)))
    private fun returnedRecord(value: JSONObject) = ManagedSyncRequestRecord.fromJson(value.getJSONObject("record"))
        .also { check(it.intent.expectedAccount == binding.account) }
    fun recoveryReceipt(record: ManagedSyncRequestRecord): ManagedCycleReceipt? {
        val data = command(JSONObject().put("command", "recovery_receipt").put("expected", expected(record)))
        return if (data.isNull("receipt")) null else ManagedCycleReceipt.fromJson(data.getJSONObject("receipt"))
    }
    fun recover(record: ManagedSyncRequestRecord, receipt: ManagedCycleReceipt): ManagedCycleReceipt {
        check(receipt.account == binding.account && receipt.appId == record.appId && receipt.operationId == record.operationId)
        // A recovered receipt can belong to the prior Provider instance; the native
        // controller checks the durable request/attachment/receipt before giving a cleanup-only owner.
        return ManagedCycleReceipt.fromJson(command(JSONObject().put("command", "recover").put("expected", expected(record))
            .put("receipt", receipt.toJson())).getJSONObject("receipt")).also { check(it == receipt) }
    }
    /** Revalidate before each synchronous local journal batch; do not use an old cached reply as a new admission. */
    fun validateRecovery(receipt: ManagedCycleReceipt): ManagedRecoveryBinding {
        check(receipt.account == binding.account)
        val data = command(JSONObject().put("command", "validate_recovery").put("cycle_nonce", receipt.nonce))
        val actual = ManagedCycleReceipt.fromJson(data.getJSONObject("receipt"))
        val approval = ManagedSyncRequestRecord.fromJson(data.getJSONObject("approval"))
        val provider = data.text("provider_instance")
        check(actual == receipt && provider == instance && approval.intent.expectedAccount == binding.account &&
            approval.appId == receipt.appId && approval.operationId == receipt.operationId &&
            approval.revision == receipt.approvalRevision && approval.selectedMode == receipt.selectedMode &&
            approval.attachmentId == receipt.attachmentId)
        return ManagedRecoveryBinding(approval, provider, actual)
    }
    /** Call only after the owned platform worker and local journal reconciliation actually finish. */
    fun finish(receipt: ManagedCycleReceipt, cleanupError: String? = null, completion: ManagedRunCompletion? = null) {
        check(receipt.account == binding.account)
        require(cleanupError == null || cleanupError.toByteArray(Charsets.UTF_8).size <= 4096)
        check(command(JSONObject().put("command", "finish").put("cycle_nonce", receipt.nonce)
            .put("cleanup_error", cleanupError ?: JSONObject.NULL)
            .put("completion", if (cleanupError == null) completion?.toJsonOrNull() ?: JSONObject.NULL else JSONObject.NULL)).getBoolean("finished"))
    }
    /** Exact durable native terminal proof; null is not proof of successful finish. */
    fun completedCycle(receipt: ManagedCycleReceipt): ManagedCycleCompletion? {
        check(receipt.account == binding.account)
        val data = command(JSONObject().put("command", "completed_cycle").put("receipt", receipt.toJson()))
        return if (data.isNull("completion")) null else ManagedCycleCompletion.fromJson(data.getJSONObject("completion"))
            .also { check(it.receipt == receipt) }
    }
    /** Only after the matching platform in-flight journal has been durably cleared. */
    fun acknowledgeCycleCompletion(receipt: ManagedCycleReceipt) {
        check(receipt.account == binding.account)
        check(command(JSONObject().put("command", "acknowledge_cycle_completion").put("receipt", receipt.toJson()))
            .getBoolean("acknowledged"))
    }
    fun execute(receipt: ManagedCycleReceipt, operation: ManagedDataOperation): JSONObject {
        check(receipt.account == binding.account && receipt.providerInstance == instance)
        return command(JSONObject().put("command", "execute").put("cycle_nonce", receipt.nonce).put("operation", operation.json()))
    }
    fun release() { check(command(JSONObject().put("command", "release")).getBoolean("released")) }
}

internal sealed interface ManagedDataOperation {
    fun json(): JSONObject
    data object Bundle : ManagedDataOperation { override fun json() = JSONObject().put("kind", "bundle") }
    data class FileGetRange(val path: String, val offset: Long, val length: Int) : ManagedDataOperation {
        override fun json() = range("file_get_range", offset, length).put("path", path)
    }
    class FilePut(val path: String, bytes: ByteArray) : ManagedDataOperation {
        private val bytes = bytes.copyOf().also { require(it.size <= 32768) }
        override fun json() = JSONObject().put("kind", "file_put").put("path", path).put("bytes", bytes.json())
    }
    data class ManifestGetRange(val offset: Long, val length: Int, val expectedHash: String?) : ManagedDataOperation {
        override fun json() = range("manifest_get_range", offset, length).put("expected_hash", expectedHash ?: JSONObject.NULL)
    }
    data class EntriesRead(val start: Long, val limit: Int) : ManagedDataOperation {
        override fun json(): JSONObject { require(start >= 0 && limit in 1..64); return JSONObject().put("kind", "entries_read").put("start", start).put("limit", limit) }
    }
    class EntriesAppend(entry: ByteArray) : ManagedDataOperation {
        private val entry = entry.copyOf().also { require(it.size <= 32768) }
        override fun json() = JSONObject().put("kind", "entries_append").put("entry", entry.json())
    }
}
private fun range(kind: String, offset: Long, length: Int): JSONObject {
    require(offset >= 0 && length in 1..32768)
    return JSONObject().put("kind", kind).put("offset", offset).put("length", length)
}
private fun ByteArray.json() = JSONArray().also { array -> forEach { array.put(it.toInt() and 255) } }
private fun hex(value: String, size: Int) = value.length == size && value.all { it in '0'..'9' || it in 'a'..'f' }
private fun offMain() { check(Looper.myLooper() != Looper.getMainLooper()) { "Managed folder JNI must run off the UI thread" } }
private fun JSONObject.text(key: String): String = get(key).let { require(it is String); it }
private fun JSONObject.nonnegativeLong(key: String): Long = get(key).let {
    require(it is Int || it is Long); (it as Number).toLong().also { value -> require(value >= 0) }
}
private fun JSONObject.exact(vararg fields: String) { require(keys().asSequence().toSet() == fields.toSet()) }
