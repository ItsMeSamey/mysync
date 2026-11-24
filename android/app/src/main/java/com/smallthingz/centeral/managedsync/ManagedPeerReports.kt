package com.smallthingz.centeral.managedsync

import android.os.Looper
import android.os.SystemClock
import org.json.JSONObject

internal data class ManagedPeerTarget(val accountPublicKey: String, val deviceId: String, val generation: Long) {
    init { require(peerHex(accountPublicKey, 64) && peerHex(deviceId, 64) && generation >= 0) }
    fun toJson() = JSONObject().put("account_public_key", accountPublicKey).put("device_id", deviceId).put("generation", generation)
}
/** Exact invocation identity only. The native controller still validates all authority. */
internal class ManagedPeerQuery internal constructor(val id: Long, val binding: ManagedNativeBinding,
    val providerInstance: String, val expected: ManagedSyncRequestRecord, val target: ManagedPeerTarget) {
    internal val serialized = JSONObject().put("binding", binding.toJson()).put("provider_instance", providerInstance)
        .put("query_id", id).put("expected", expected.toJson()).put("target", target.toJson()).toString()
}
internal enum class ManagedPeerStatus { Pending, NotAdmitted, Cancelled, Unavailable, Unsupported, ReportedRunning, ReportedCompleted }
internal data class ManagedPeerCounts(val uploaded: Long, val downloaded: Long, val deletedLocal: Long,
    val deletedRemote: Long, val conflicts: Long, val preservedLocal: Long)
internal data class ManagedPeerReceipt(val query: ManagedPeerQuery, val status: ManagedPeerStatus,
    val ageAtPeerSnapshotMs: Long?, val queryElapsedMs: Long?, val receiptAgeMs: Long,
    val counts: ManagedPeerCounts?, val observedAtElapsedRealtimeMs: Long,
    val completedView: ManagedCompletedView? = null,
    val localCompletedView: ManagedCompletedView? = null, val localAgeMs: Long? = null) {
    val terminal get() = status != ManagedPeerStatus.Pending
}
internal data class ManagedCompletedView(val appId: String, val setId: String, val publicKeys: List<String>,
    val mode: ManagedSyncMode, val checkpoint: String, val logicalEntries: Long)

internal fun managedCompletedComparison(receipt: ManagedPeerReceipt): String {
    val local = receipt.localCompletedView
    val remote = receipt.completedView
    if (receipt.status != ManagedPeerStatus.ReportedCompleted || local == null || remote == null ||
        local.appId != remote.appId || local.setId != remote.setId || local.publicKeys != remote.publicKeys)
        return "Comparison unavailable"
    return if (local.checkpoint == remote.checkpoint && local.logicalEntries == remote.logicalEntries)
        "Last completed syncs match" else "Last completed syncs differ"
}

internal class ManagedPeerUncertain(val query: ManagedPeerQuery, cause: Throwable) :
    IllegalStateException("Device report outcome is unknown; reconcile the original query", cause)

/** Separate from the data-command monitor. The runtime retains and joins its own Deferred.
 * A native terminal receipt does not mean the Kotlin worker has already returned.
 */
internal class NativeManagedPeerReports internal constructor(private val binding: ManagedNativeBinding,
    private val providerInstance: String, private val calls: ManagedNativeCalls) {
    private val guard = Any()
    private var next = 1L
    private var pending: ManagedPeerQuery? = null
    private var invoking: ManagedPeerQuery? = null
    private var closed = false
    private var dispatched = false
    private var terminal: ManagedPeerReceipt? = null

    fun reserve(expected: ManagedSyncRequestRecord, target: ManagedPeerTarget): ManagedPeerQuery = synchronized(guard) {
        check(!closed && pending == null && invoking == null && next > 0 && next < Long.MAX_VALUE)
        check(expected.intent.expectedAccount == binding.account && expected.status == ManagedSyncStatus.Approved &&
            expected.attachmentId != null && expected.selectedMode != null)
        ManagedPeerQuery(next, binding, providerInstance, ManagedSyncRequestRecord.fromJson(expected.toJson()), target)
            .also { pending = it; dispatched = false }
    }
    fun observe(query: ManagedPeerQuery): ManagedPeerReceipt {
        offPeerMain()
        synchronized(guard) {
            check(pending === query && invoking == null && !dispatched) { "The original device report is already dispatched" }
            invoking = query
            dispatched = true
        }
        return try { dispatch(query, "observe") } finally { synchronized(guard) { if (invoking === query) invoking = null } }
    }
    /** Signal only. This is allowed before observe enters native admission. */
    fun cancel(query: ManagedPeerQuery) {
        offPeerMain()
        synchronized(guard) {
            if (pending !== query && terminal?.query === query) return
            check(pending === query)
        }
        try { decode(query, calls.peer(request(query, "cancel"))) }
        catch (failure: Throwable) { throw ManagedPeerUncertain(query, failure) }
    }
    /** Only after the original worker returns. Never sends another observation.
     * An absent original is fenced against late admission. */
    fun reconcile(query: ManagedPeerQuery): ManagedPeerReceipt {
        offPeerMain()
        synchronized(guard) {
            terminal?.takeIf { pending !== query && it.query === query }?.let { return it }
            check(pending === query && invoking == null) { "Join the original device report before reconciliation" }
            invoking = query
        }
        return try { dispatch(query, "reconcile") } finally { synchronized(guard) { if (invoking === query) invoking = null } }
    }
    fun pendingQuery(): ManagedPeerQuery? = synchronized(guard) { pending }
    /** Local admission fence; the runtime must separately signal/join the original pending worker. */
    fun closeAdmission(): ManagedPeerQuery? = synchronized(guard) { closed = true; pending }
    private fun request(query: ManagedPeerQuery, operation: String) = JSONObject()
        .put("query", JSONObject(query.serialized)).put("operation", operation).toString()
    private fun dispatch(query: ManagedPeerQuery, operation: String): ManagedPeerReceipt {
        try {
            val receipt = decode(query, calls.peer(request(query, operation)))
            if (receipt.terminal) synchronized(guard) {
                check(pending === query)
                pending = null
                terminal = receipt
                next++
            }
            return receipt
        } catch (failure: Throwable) { throw ManagedPeerUncertain(query, failure) }
    }
    private fun decode(query: ManagedPeerQuery, raw: String): ManagedPeerReceipt {
        require(raw.toByteArray(Charsets.UTF_8).size <= 2 * 1024 * 1024)
        val value = JSONObject(raw)
        val accepted = value.getJSONObject("query")
        accepted.peerFields("binding", "provider_instance", "query_id", "expected", "target")
        check(accepted.peerLong("query_id") == query.id && accepted.peerText("provider_instance") == providerInstance)
        val owner = accepted.getJSONObject("binding")
        owner.peerFields("account", "account_generation", "provider_generation", "nonce")
        check(owner.peerText("account") == binding.account && owner.peerLong("account_generation") == binding.accountGeneration &&
            owner.peerText("provider_generation") == binding.providerGeneration && owner.peerText("nonce") == binding.nonce)
        check(ManagedSyncRequestRecord.fromJson(accepted.getJSONObject("expected")) == query.expected)
        val target = accepted.getJSONObject("target")
        target.peerFields("account_public_key", "device_id", "generation")
        check(target.peerText("account_public_key") == query.target.accountPublicKey &&
            target.peerText("device_id") == query.target.deviceId && target.peerLong("generation") == query.target.generation)
        val status = when (value.peerText("status")) {
            "pending" -> ManagedPeerStatus.Pending
            "not_admitted" -> ManagedPeerStatus.NotAdmitted
            "cancelled" -> ManagedPeerStatus.Cancelled
            "unavailable" -> ManagedPeerStatus.Unavailable
            "unsupported" -> ManagedPeerStatus.Unsupported
            "reported_running" -> ManagedPeerStatus.ReportedRunning
            "reported_completed" -> ManagedPeerStatus.ReportedCompleted
            else -> error("Unknown device report status")
        }
        val reported = status == ManagedPeerStatus.ReportedRunning || status == ManagedPeerStatus.ReportedCompleted
        val age = if (reported) value.peerLong("age_at_peer_snapshot_ms").also { require(it <= 0xffffffffL) } else null
        val elapsed = if (reported) value.peerLong("query_elapsed_ms") else null
        val counts = if (status == ManagedPeerStatus.ReportedCompleted) value.getJSONObject("counts").let {
            it.peerFields("uploaded", "downloaded", "deleted_local", "deleted_remote", "conflicts", "preserved_local")
            ManagedPeerCounts(it.peerLong("uploaded"), it.peerLong("downloaded"), it.peerLong("deleted_local"),
                it.peerLong("deleted_remote"), it.peerLong("conflicts"), it.peerLong("preserved_local"))
        } else null
        val fields = mutableSetOf("query", "status", "receipt_age_ms")
        if (reported) fields.addAll(listOf("age_at_peer_snapshot_ms", "query_elapsed_ms"))
        if (counts != null) fields.add("counts")
        val remoteView = value.optJSONObject("completed_view")?.let {
            check(status == ManagedPeerStatus.ReportedCompleted)
            fields.add("completed_view")
            decodeCompletedView(query, it)
        }
        val localView = value.optJSONObject("local_completed_view")?.let {
            fields.addAll(listOf("local_completed_view", "local_age_ms"))
            decodeCompletedView(query, it)
        }
        val localAge = localView?.let { value.peerLong("local_age_ms") }
        require(value.keys().asSequence().toSet() == fields)
        return ManagedPeerReceipt(query, status, age, elapsed, value.peerLong("receipt_age_ms"), counts,
            SystemClock.elapsedRealtime(), remoteView, localView, localAge)
    }
}

private fun decodeCompletedView(query: ManagedPeerQuery, value: JSONObject): ManagedCompletedView {
    value.peerFields("schema", "app_id", "set_id", "public_keys", "mode", "checkpoint", "logical_entries")
    require(value.peerLong("schema") == 1L)
    val app = value.peerText("app_id")
    val set = value.peerText("set_id")
    require(app == query.expected.appId && peerHex(set, 32))
    val keys = value.getJSONArray("public_keys").let { array ->
        require(array.length() == 3)
        (0..2).map { index -> array.get(index).let { require(it is String && peerHex(it, 64)); it } }
    }
    listOf("files", "manifest", "entries").forEachIndexed { index, role ->
        val expected = query.expected.intent.expectedBundle.single { it.key.appId == app && it.key.resourceId == "sync/$set/$role" }
        require(keys[index] == expected.publicKey)
    }
    val checkpoint = value.peerText("checkpoint").also { require(peerHex(it, 64)) }
    return ManagedCompletedView(app, set, keys, ManagedSyncMode.parse(value.peerText("mode")), checkpoint,
        value.peerLong("logical_entries"))
}

/** Optional real completed-run metadata, not authority or a cleanup receipt. */
internal data class ManagedRunCompletion(val checkpoint: String, val logicalEntries: Long,
    val uploaded: Long, val downloaded: Long, val deletedLocal: Long, val deletedRemote: Long,
    val conflicts: Long, val preservedLocal: Long) {
    fun toJsonOrNull(): JSONObject? {
        if (!peerHex(checkpoint, 64) || listOf(logicalEntries, uploaded, downloaded, deletedLocal,
                deletedRemote, conflicts, preservedLocal).any { it < 0 }) return null
        return JSONObject().put("checkpoint", checkpoint).put("logical_entries", logicalEntries)
            .put("uploaded", uploaded).put("downloaded", downloaded).put("deleted_local", deletedLocal)
            .put("deleted_remote", deletedRemote).put("conflicts", conflicts).put("preserved_local", preservedLocal)
    }
}
private fun offPeerMain() { check(Looper.myLooper() != Looper.getMainLooper()) { "Device report JNI must run off the UI thread" } }
private fun peerHex(value: String, length: Int) = value.length == length && value.all { it in '0'..'9' || it in 'a'..'f' }
private fun JSONObject.peerText(key: String): String = get(key).let { require(it is String); it }
private fun JSONObject.peerLong(key: String): Long = get(key).let {
    require(it is Long || it is Int); (it as Number).toLong().also { value -> require(value >= 0) }
}
private fun JSONObject.peerFields(vararg names: String) { require(keys().asSequence().toSet() == names.toSet()) }
