package com.smallthingz.centeral.network

import android.content.Context
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.transfer.resolvePrivateContextRoot
import org.json.JSONObject
import java.io.File

internal data class VpnPending(
    val owner: VpnOwner, val exit: VpnExit, val nonce: String, val operation: VpnOperation?,
    val sessionId: String?, val dispatched: Boolean,
) {
    fun json() = JSONObject().put("account", owner.account).put("account_generation", owner.accountGeneration)
        .put("provider_generation", owner.providerGeneration).put("peer_account", exit.account).put("peer_device", exit.device)
        .apply { if (exit.requireIpv6) put("require_ipv6", true) }.put("access", exit.access.wire).put("nonce", nonce).put("operation_id", operation?.json() ?: JSONObject.NULL)
        .apply { exit.systemDns?.let { put("system_dns_review", it.json()) } }
        .put("session_id", sessionId ?: JSONObject.NULL).put("dispatched", dispatched)
    companion object {
        fun parse(value: JSONObject): VpnPending {
            val legacyKeys = setOf("account", "account_generation", "provider_generation", "peer_account", "peer_device", "access", "nonce", "session_id", "dispatched")
            val keys = value.keys().asSequence().toSet() - "require_ipv6" - "system_dns_review"
            require(!value.has("require_ipv6") || value.get("require_ipv6") is Boolean)
            require(keys == legacyKeys || keys == legacyKeys + "operation_id")
            for (key in listOf("account", "provider_generation", "peer_account", "peer_device", "access", "nonce")) require(value.get(key) is String)
            require(value.get("dispatched") is Boolean)
            require(value.get("session_id") === JSONObject.NULL || value.get("session_id") is String)
            val rawOperation = if (value.has("operation_id")) value.get("operation_id") else JSONObject.NULL
            require(rawOperation === JSONObject.NULL || rawOperation is JSONObject)
            val op = (rawOperation as? JSONObject)?.let {
                require(it.keys().asSequence().toSet() == setOf("namespace", "sequence") && it.get("namespace") is String)
                VpnOperation(it.getString("namespace"), it.exactLong("sequence"))
            }
            val systemDns = if (value.has("system_dns_review")) {
                requireNotNull(op)
                VpnSystemDnsReview.parse(value.getJSONObject("system_dns_review"))
            } else null
            return VpnPending(VpnOwner(value.getString("account"), value.exactLong("account_generation"), value.getString("provider_generation")),
                VpnExit(value.getString("peer_account"), value.getString("peer_device"), VpnAccess.entries.single { it.wire == value.getString("access") }, value.optBoolean("require_ipv6", false), systemDns),
                value.getString("nonce").also { require(it.matches(Regex("[0-9a-f]{32}"))) }, op,
                if (value.isNull("session_id")) null else value.getString("session_id"), value.getBoolean("dispatched"))
        }
    }
}

/** One process owns this app-private journal. Every new operation is durable before JNI dispatch. */
internal class VpnJournal(context: Context) {
    private val application = context.applicationContext
    private val filesRoot = resolvePrivateContextRoot(application.filesDir)
    private val directory = File(filesRoot, "network-vpn")
    private val stateFile = File(directory, "session-state.json")
    private val legacy = application.getSharedPreferences("centeral_network_vpn_cleanup", Context.MODE_PRIVATE)
    private data class State(val namespace: String, val next: Long, val pending: VpnPending?) {
        fun json() = JSONObject().put("version", 2).put("namespace", namespace).put("next", next)
            .put("pending", pending?.json() ?: JSONObject.NULL)
    }
    companion object { private val lock = Any() }
    fun exists(): Boolean = synchronized(lock) { legacy.contains("pending") || state()?.pending != null }
    fun load(): VpnPending? = synchronized(lock) {
        val current = state()?.pending
        val old = legacy.getString("pending", null)?.let { VpnPending.parse(JSONObject(it)) }
        check(current == null || old == null) { "Two retained VPN operations require reconciliation" }
        current ?: old
    }
    fun allocate(owner: VpnOwner, exit: VpnExit, nonce: String): VpnPending = synchronized(lock) {
        check(!exists()) { "Previous VPN cleanup is pending" }
        val saved = state() ?: State(VpnWire.nonce(), 1, null)
        check(saved.next in 1 until Long.MAX_VALUE) { "VPN operation sequence exhausted; namespace history was preserved" }
        val pending = VpnPending(owner, exit, nonce, VpnOperation(saved.namespace, saved.next), null, false)
        publish(State(saved.namespace, saved.next + 1, pending))
        pending
    }
    fun update(expected: VpnPending, next: VpnPending) = synchronized(lock) {
        check(load() == expected && expected.operation != null && next.operation == expected.operation &&
            next.owner == expected.owner && next.exit == expected.exit && next.nonce == expected.nonce)
        val saved = checkNotNull(state()); publish(saved.copy(pending = next))
    }
    /** A Provider retirement acknowledgment is distinct from TUN/lane closure; callers prove both. */
    fun retire(expected: VpnPending, providerRetired: Boolean) = synchronized(lock) {
        check(load() == expected)
        check(!expected.dispatched || providerRetired) { "An uncertain dispatch needs the original Provider retirement barrier" }
        ensureDirectory()
        val id = expected.operation?.let { "${it.namespace}-${it.sequence}" } ?: "legacy-${expected.nonce}"
        val receipt = File(directory, "retired-$id.json")
        val value = JSONObject().put("version", 1).put("pending", expected.json()).put("provider_retired", providerRetired)
        // Exact existing receipts are synced again before pending can be cleared.
        VpnJournalStorage.write(receipt, value, immutable = true, validate = { check(it.sameJson(value)) },
            replacement = { old, next -> check(old.sameJson(next)) })
        if (expected.operation == null) {
            check(legacy.edit().remove("pending").commit()) { "Legacy cleanup persistence remains unknown" }
        } else {
            val saved = checkNotNull(state()); check(saved.pending == expected); publish(saved.copy(pending = null))
        }
    }
    private fun state(): State? {
        val stat = try { Os.lstat(directory.path) } catch (failure: android.system.ErrnoException) {
            if (failure.errno == OsConstants.ENOENT) return null else throw failure
        }
        validateDirectory(stat)
        val value = VpnJournalStorage.read(stateFile, validate = { parseState(it) }, replacement = ::validateReplacement) ?: return null
        return parseState(value)
    }
    private fun parseState(value: JSONObject): State {
        require(value.keys().asSequence().toSet() == setOf("version", "namespace", "next", "pending"))
        require(value.get("version") is Int && value.getInt("version") == 2 && value.get("namespace") is String)
        val namespace = value.getString("namespace"); require(namespace.matches(Regex("[0-9a-f]{32}")))
        val next = value.exactLong("next"); require(next > 0)
        val rawPending = value.get("pending"); require(rawPending === JSONObject.NULL || rawPending is JSONObject)
        val pending = (rawPending as? JSONObject)?.let(VpnPending::parse)
        val operation = pending?.operation
        require(pending == null || (operation != null && operation.namespace == namespace && operation.sequence < next))
        return State(namespace, next, pending)
    }
    private fun validateReplacement(before: JSONObject, after: JSONObject) {
        val old = parseState(before); val next = parseState(after)
        check(old.namespace == next.namespace && next.next >= old.next && next.next - old.next <= 1)
        if (old.pending == null) {
            check((next.pending == null && next.next == old.next) ||
                (next.pending?.operation?.sequence == old.next && next.next == old.next + 1))
        } else {
            check(next.next == old.next)
            val replacement = next.pending
            if (replacement == null) {
                val operation = checkNotNull(old.pending.operation)
                val receipt = File(directory, "retired-${operation.namespace}-${operation.sequence}.json")
                val saved = VpnJournalStorage.read(receipt, validate = { value ->
                    check(value.keys().asSequence().toSet() == setOf("version", "pending", "provider_retired") &&
                        value.get("version") is Int && value.getInt("version") == 1 && value.get("provider_retired") is Boolean &&
                        VpnPending.parse(value.getJSONObject("pending")) == old.pending &&
                        (!old.pending.dispatched || value.getBoolean("provider_retired")))
                }, replacement = { a, b -> check(a.sameJson(b)) })
                check(saved != null) { "Pending state cannot clear without its exact retirement receipt" }
                VpnJournalStorage.syncExisting(receipt)
            } else check(replacement.owner == old.pending.owner && replacement.exit == old.pending.exit &&
                replacement.nonce == old.pending.nonce && replacement.operation == old.pending.operation &&
                (!old.pending.dispatched || replacement.dispatched) &&
                (old.pending.sessionId == null || replacement.sessionId == old.pending.sessionId))
        }
    }
    private fun publish(value: State) {
        ensureDirectory(); VpnJournalStorage.write(stateFile, value.json(), immutable = false,
            validate = { parseState(it) }, replacement = ::validateReplacement)
    }
    private fun ensureDirectory() {
        if (!directory.exists()) { check(directory.mkdir()); Os.chmod(directory.path, 0x1c0) }
        validateDirectory(Os.lstat(directory.path))
        VpnJournalStorage.syncDirectory(filesRoot)
    }
    private fun validateDirectory(stat: android.system.StructStat) {
        check(stat.st_uid == Os.getuid() && (stat.st_mode and OsConstants.S_IFMT) == OsConstants.S_IFDIR && (stat.st_mode and 0x12) == 0)
    }
}

private fun JSONObject.exactLong(key: String): Long {
    val value = get(key); require(value is Int || value is Long)
    return (value as Number).toLong()
}
