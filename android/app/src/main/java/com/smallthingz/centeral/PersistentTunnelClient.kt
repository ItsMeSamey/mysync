package com.smallthingz.centeral

import android.content.Context
import java.security.SecureRandom
import org.json.JSONArray
import org.json.JSONObject

internal data class PersistentTunnelView(
    val id: String, val name: String, val phase: String, val host: String?, val port: Int?,
    val activeConnections: Long, val acceptedConnections: Long, val cleanupConnections: Long,
    val currentProvider: Boolean,
    val transport: String = "tcp",
    val recordedError: String? = null,
)

internal interface PersistentTunnelJournal {
    fun read(account: String): JSONObject
    fun update(account: String, change: (JSONObject) -> Unit): JSONObject
}

/** Separate from legacy one-use cleanup: a session ID is never a listener operation ID. */
internal class PreferencesPersistentTunnelJournal(context: Context, appId: String,
    preferenceName: String = "builtin_persistent_tunnel_operations_v1") : PersistentTunnelJournal {
    private val preferences = context.applicationContext.getSharedPreferences(preferenceName, Context.MODE_PRIVATE)
    private val prefix = "$appId:"
    init { require(appId in setOf("com.smallthingz.centeral.tunnels", "com.smallthingz.centeral.tunnels.qa")) }
    override fun read(account: String): JSONObject = synchronized(preferences) { readLocked(account) }
    override fun update(account: String, change: (JSONObject) -> Unit): JSONObject = synchronized(preferences) {
        val value = readLocked(account)
        change(value)
        validate(value, account)
        val encoded = value.toString()
        check(encoded.toByteArray(Charsets.UTF_8).size <= 1024 * 1024) { "Tunnel operation history is full." }
        check(preferences.edit().putString(prefix + account, encoded).commit()) {
            "Tunnel operation history was not confirmed. Retry cleanup before opening another listener."
        }
        JSONObject(encoded)
    }
    private fun readLocked(account: String): JSONObject {
        require(Regex("[0-9a-f]{64}").matches(account))
        val encoded = preferences.getString(prefix + account, null)
        val value = if (encoded == null) JSONObject().put("version", 1).put("account", account)
            .put("namespace", randomNamespace()).put("next", 1L).put("retired", 0L).put("entries", JSONArray())
        else {
            check(encoded.toByteArray(Charsets.UTF_8).size <= 1024 * 1024)
            JSONObject(encoded)
        }
        validate(value, account)
        return value
    }
    companion object {
        private fun randomNamespace() = ByteArray(16).also(SecureRandom()::nextBytes)
            .joinToString("") { "%02x".format(it.toInt() and 255) }
        internal fun validate(value: JSONObject, account: String) {
            val version = value.strictLong("version")
            require(version in 1L..2L && value.getString("account") == account)
            require(Regex("[0-9a-f]{32}").matches(value.getString("namespace")))
            val retired = value.strictLong("retired")
            val next = value.strictLong("next")
            require(next > 0 && retired < next)
            val entries = value.getJSONArray("entries")
            require(entries.length() <= 256 && next - retired - 1 == entries.length().toLong())
            for (index in 0 until entries.length()) {
                val entry = entries.getJSONObject(index)
                require(entry.strictLong("sequence") == retired + index + 1)
                require(Regex("[0-9a-f]{64}").matches(entry.getString("provider")))
                entry.strictLong("generation")
                require(entry.get("uncertain") is Boolean && entry.get("closing") is Boolean)
                require(entry.getString("name").isNotBlank() && entry.getString("name").length <= 512)
                val request = entry.getJSONObject("request")
                val expectedKeys = if (request.has("transport")) setOf("target", "tunnel_id", "local_port", "transport")
                    else setOf("target", "tunnel_id", "local_port")
                require(request.keys().asSequence().toSet() == expectedKeys)
                if (request.has("transport")) require(version == 2L && request.get("transport") == "udp")
                require(Regex("[0-9a-f]{32}").matches(request.getString("tunnel_id")))
                require(request.strictLong("local_port") == 0L)
                val target = request.getJSONObject("target")
                require(target.getString("type") in setOf("device", "account_device"))
                require(Regex("[A-Za-z0-9_-]{1,256}").matches(target.getString("device_id")))
                if (target.getString("type") == "account_device") require(Regex("[0-9a-f]{64}").matches(target.getString("public_key")))
                if (entry.has("receipt")) PersistentTunnelClient.validateReceipt(value, entry, entry.getJSONObject("receipt"))
            }
            if (value.has("retire_intent")) {
                val through = value.strictLong("retire_intent")
                require(through > retired && through < next)
                for (index in 0 until (through - retired).toInt()) {
                    require(PersistentTunnelClient.terminal(entries.getJSONObject(index).getJSONObject("receipt")))
                }
            }
        }
    }
}

/** Serial model worker drives this owner. No Open is replayed by refresh or reconstruction. */
internal class PersistentTunnelClient(
    private val owner: BuiltInTunnelBinding,
    private val transport: BuiltInTunnelRequest,
    private val journal: PersistentTunnelJournal,
    private val current: () -> Boolean,
) {
    init { require(Regex("[0-9a-f]{64}").matches(checkNotNull(owner.providerGeneration))) }

    fun views(): List<PersistentTunnelView> {
        val ledger = journal.read(owner.accountId)
        return ledger.entries().mapNotNull { entry ->
            val receipt = entry.optJSONObject("receipt")
            if (receipt != null && terminal(receipt)) return@mapNotNull null
            val forward = receipt?.optJSONObject("forward")
            val close = receipt?.optJSONObject("close")
            val udpClose = receipt?.optJSONObject("udp_close")
            val verifiedOwner = entry.optString("verified_provider") == owner.providerGeneration
            val available = verifiedOwner && !entry.getBoolean("uncertain") && receipt?.optBoolean("provider_current") == true &&
                receipt.optString("phase") == "open" && forward?.optString("state") == "listening"
            val transport = entryTransport(entry)
            PersistentTunnelView(key(ledger, entry), entry.getString("name"),
                if (entry.getBoolean("uncertain") || !verifiedOwner) "unknown" else receipt?.optString("phase") ?: "pending",
                if (available) forward?.getString("host") else null,
                if (available) forward?.getInt("port") else null,
                forward?.strictLong("active_connections") ?: 0, forward?.strictLong("accepted_connections") ?: 0,
                if (entryTransport(entry) == "udp" && udpClose != null) udpClose.getJSONArray("pending_associations").length().toLong() +
                    udpClose.strictLong("untracked_cleanup_associations")
                else if (forward != null) forward.strictLong("pending_cleanup_connections") + forward.strictLong("untracked_cleanup_connections")
                else (close?.getJSONArray("pending_connections")?.length()?.toLong() ?: 0) + (close?.strictLong("untracked_cleanup_connections") ?: 0),
                verifiedOwner && receipt?.optBoolean("provider_current") == true, transport,
                recordedError = if (transport == "tcp") forward?.opt("last_error") as? String else null)
        }
    }

    fun open(remote: TunnelDescriptor) {
        check(current()) { "The account session changed. Reopen Tunnels." }
        require(remote.active && remote.transport in setOf("tcp", "udp"))
        refresh()
        val reserved = journal.update(owner.accountId) { ledger ->
            check(ledger.entries().none { unresolved(it) }) { "Resolve the previous listener operation first." }
            check(ledger.entries().none { entry -> entry.optJSONObject("receipt")?.let { !terminal(it) } == true &&
                same(entry.getJSONObject("request").getJSONObject("target"), remote.target(owner.accountId)) &&
                entry.getJSONObject("request").getString("tunnel_id") == remote.tunnelId }) { "This service already has a local listener." }
            if (remote.transport == "udp") ledger.put("version", 2)
            val sequence = ledger.strictLong("next")
            check(sequence < Long.MAX_VALUE) { "Tunnel operation sequence is exhausted." }
            ledger.getJSONArray("entries").put(JSONObject().put("sequence", sequence).put("provider", owner.providerGeneration)
                .put("generation", owner.accountGeneration).put("name", remote.name).put("uncertain", true).put("closing", false)
                .put("request", JSONObject().put("target", remote.target(owner.accountId)).put("tunnel_id", remote.tunnelId).put("local_port", 0)
                    .also { if (remote.transport == "udp") it.put("transport", "udp") }))
            ledger.put("next", sequence + 1)
        }
        val entry = reserved.entries().last()
        check(current()) { "The account changed before listener admission. Its saved intent needs cleanup." }
        val request = JSONObject(entry.getJSONObject("request").toString())
        request.put("operation", operationName("open", entry)).put("operation_id", operationId(reserved, entry))
            .put("expected_account", owner.accountId)
        // An uncertain reply leaves the committed intent. Refresh performs Get only.
        val receipt = requireNotNull(rpc(request, responseKind(entry)).nullableObject("data"))
        observe(reserved, entry, receipt)
        if (receipt.getString("phase") in setOf("failed", "cancelled", "closed")) {
            throw BuiltInTunnelFailure("terminal_admission", if (remote.transport == "udp")
                "The service did not leave an open UDP port. Refresh or try opening it again."
                else "The service did not leave an open TCP listener. Refresh or try opening it again.")
        }
    }

    fun refresh() {
        retireAcknowledgedPrefix()
        val ledger = journal.read(owner.accountId)
        ledger.entries().forEach { entry ->
            if (entry.optJSONObject("receipt")?.let(::terminal) == true) return@forEach
            val value = rpc(command(operationName("get", entry), ledger, entry), responseKind(entry)).nullableObject("data")
            if (value == null) {
                change(entry.strictLong("sequence")) { it.put("uncertain", true) }
            } else observe(ledger, entry, value)
        }
        retireAcknowledgedPrefix()
    }

    fun close(id: String) {
        val ledger = journal.read(owner.accountId)
        val entry = ledger.entries().singleOrNull { key(ledger, it) == id } ?: return
        if (entry.optJSONObject("receipt")?.let(::terminal) == true) { retireAcknowledgedPrefix(); return }
        val queried = rpc(command(operationName("get", entry), ledger, entry), responseKind(entry)).nullableObject("data")
        if (queried != null) {
            observe(ledger, entry, queried)
            if (terminal(queried)) { retireAcknowledgedPrefix(); return }
            check(queried.getBoolean("provider_current") && queried.getString("phase") != "interrupted") {
                "The original listener owner is unavailable. Cleanup remains unresolved."
            }
        } else check(entry.getString("provider") == owner.providerGeneration && !entry.has("forward_id")) {
            "The original Provider has no recoverable listener receipt. Cleanup remains unresolved."
        }
        change(entry.strictLong("sequence")) { it.put("closing", true).put("uncertain", true) }
        val value = requireNotNull(rpc(command(operationName("close", entry), ledger, entry),
            responseKind(entry)).nullableObject("data"))
        observe(ledger, entry, value)
        check(terminal(value)) { "Listener cleanup is still pending. Retry cleanup for this same operation." }
        retireAcknowledgedPrefix()
    }

    fun closeOwned() {
        val failures = mutableListOf<Throwable>()
        val ledger = journal.read(owner.accountId)
        ledger.entries().forEach { entry -> runCatching { close(key(ledger, entry)) }.onFailure(failures::add) }
        if (failures.isNotEmpty()) throw IllegalStateException("Listener cleanup remains pending.").also { error ->
            failures.forEach(error::addSuppressed)
        }
    }

    private fun observe(ledger: JSONObject, entry: JSONObject, receipt: JSONObject) {
        validateReceipt(ledger, entry, receipt)
        change(entry.strictLong("sequence")) { saved ->
            saved.optJSONObject("receipt")?.let { old ->
                check(old.getString("provider_instance") == receipt.getString("provider_instance")) { "The operation's original Provider identity changed." }
            }
            val forward = receipt.optJSONObject("forward")
            val close = receipt.optJSONObject("close")
            val observedId = forward?.getString("id") ?: receipt.optJSONObject("udp_close")?.getString("forward_id") ?: close?.getString("forward_id")
            if (saved.has("forward_id")) check(observedId == saved.getString("forward_id")) {
                "The admitted listener disappeared from its receipt."
            }
            if (observedId != null) saved.put("forward_id", observedId)
            if (forward != null) {
                val endpoint = JSONObject().put("id", forward.getString("id")).put("host", forward.getString("host")).put("port", forward.getInt("port"))
                saved.optJSONObject("endpoint")?.let { check(same(it, endpoint)) { "The saved listener endpoint changed." } }
                saved.put("endpoint", endpoint)
            }
            saved.put("receipt", receipt).put("uncertain", false).put("verified_provider", owner.providerGeneration)
        }
    }

    private fun change(sequence: Long, action: (JSONObject) -> Unit) {
        journal.update(owner.accountId) { ledger -> action(ledger.entries().single { it.strictLong("sequence") == sequence }) }
    }
    private fun retireAcknowledgedPrefix() {
        val ledger = journal.read(owner.accountId)
        val terminal = ledger.entries().takeWhile { it.optJSONObject("receipt")?.let(::terminal) == true }
        val through = if (ledger.has("retire_intent")) ledger.strictLong("retire_intent") else terminal.lastOrNull()?.strictLong("sequence") ?: return
        journal.update(owner.accountId) { it.put("retire_intent", through) }
        rpc(JSONObject().put("operation", if (ledger.strictLong("version") == 2L) "retire_persistent_forward_operations_through"
            else "retire_persistent_tcp_forward_operations_through")
            .put("namespace", ledger.getString("namespace")).put("through", through).put("expected_account", owner.accountId), "applied")
        journal.update(owner.accountId) { saved ->
            check(saved.strictLong("retire_intent") == through)
            saved.put("entries", JSONArray(saved.entries().filter { it.strictLong("sequence") > through }))
                .put("retired", through).remove("retire_intent")
        }
    }
    private fun rpc(value: JSONObject, expected: String): JSONObject {
        val reply = JSONObject(transport.send(owner, value.toString()))
        if (reply.optString("result") == "error") {
            val code = reply.optJSONObject("data")?.optString("code").orEmpty()
            throw BuiltInTunnelFailure(code.take(64), "The listener operation was not confirmed. Retry cleanup or refresh.")
        }
        check(reply.optString("provider_generation") == owner.providerGeneration) { "The Provider owner changed. The saved listener needs recovery." }
        check(reply.optString("result") == expected) { "The Provider returned an unexpected listener response." }
        return reply
    }
    private fun command(name: String, ledger: JSONObject, entry: JSONObject) = JSONObject().put("operation", name)
        .put("operation_id", operationId(ledger, entry)).put("expected_account", owner.accountId)
        .also { if (entryTransport(entry) == "udp") it.put("transport", "udp") }

    companion object {
        private fun operationId(ledger: JSONObject, entry: JSONObject) = JSONObject().put("namespace", ledger.getString("namespace"))
            .put("sequence", entry.strictLong("sequence"))
        private fun key(ledger: JSONObject, entry: JSONObject) = ledger.getString("namespace") + ":" + entry.strictLong("sequence")
        private fun unresolved(entry: JSONObject): Boolean {
            val receipt = entry.optJSONObject("receipt") ?: return true
            if (terminal(receipt)) return false
            val forward = receipt.optJSONObject("forward")
            return entry.getBoolean("uncertain") || entry.getBoolean("closing") || !receipt.getBoolean("provider_current") ||
                receipt.getString("phase") != "open" || forward?.optString("state") != "listening" ||
                (forward?.strictLong("pending_cleanup_connections") ?: 1L) != 0L || (forward?.strictLong("untracked_cleanup_connections") ?: 1L) != 0L
        }
        private fun entryTransport(entry: JSONObject): String = entry.getJSONObject("request").optString("transport", "tcp")
        private fun operationName(action: String, entry: JSONObject): String =
            if (entryTransport(entry) == "udp") "${action}_persistent_forward_operation" else "${action}_persistent_tcp_forward_operation"
        private fun responseKind(entry: JSONObject): String =
            if (entryTransport(entry) == "udp") "forward_operation" else "persistent_forward_operation"
        private fun baseRequest(entry: JSONObject): JSONObject = JSONObject(entry.getJSONObject("request").toString()).also { it.remove("transport") }
        internal fun terminal(receipt: JSONObject): Boolean {
            val transport = if (receipt.has("transport")) receipt.get("transport") else "tcp"
            if (transport !in setOf("tcp", "udp")) return false
            val udpClose = receipt.optJSONObject("udp_close")
            if (transport == "tcp" && udpClose != null) return false
            if (transport == "udp" && !receipt.isNull("close")) return false
            return when (receipt.getString("phase")) {
                "failed", "cancelled" -> receipt.isNull("forward") && receipt.isNull("close") && udpClose == null
                "closed" -> if (transport == "udp") udpClose?.let { close ->
                    close.get("local_listener_joined") == true && close.get("local_workers_joined") == true &&
                        close.get("local_session_closes_accepted") == true && close.get("remote_socket_join") == "not_observed" &&
                        close.getJSONArray("pending_associations").length() == 0 && close.strictLong("untracked_cleanup_associations") == 0L
                } == true else receipt.optJSONObject("close")?.let { close -> close.getBoolean("local_closed") &&
                    close.getBoolean("remote_confirmed") && close.getJSONArray("pending_connections").length() == 0 &&
                    close.strictLong("untracked_cleanup_connections") == 0L } == true
                else -> false
            }
        }
        internal fun validateReceipt(ledger: JSONObject, entry: JSONObject, value: JSONObject) {
            require(same(value.getJSONObject("operation_id"), operationId(ledger, entry)))
            val transport = entryTransport(entry)
            if (transport == "udp") require(value.get("transport") == "udp")
            else require(!value.has("transport") || value.get("transport") == "tcp")
            require(value.getString("account_public_key") == ledger.getString("account"))
            require(value.getString("provider_instance").let { it.isNotBlank() && it.length <= 256 })
            require(value.get("provider_current") is Boolean)
            val phase = value.getString("phase")
            require(phase in setOf("pending", "open", "closing", "closed", "failed", "cancelled", "interrupted"))
            val request = value.nullableObject("request")
            if (request == null) require(phase == "cancelled") else require(same(request, baseRequest(entry)))
            val forward = value.nullableObject("forward")
            if (forward != null) {
                require(forward.getString("id").let { it.isNotBlank() && it.length <= 256 })
                require(same(forward.getJSONObject("target"), entry.getJSONObject("request").getJSONObject("target")))
                require(forward.getString("tunnel_id") == entry.getJSONObject("request").getString("tunnel_id"))
                require(forward.getString("host") == "127.0.0.1" && forward.strictLong("port") in 1..65535)
                require(forward.getString("state") in setOf("listening", "closing", "cleanup_pending", "closed"))
                for (key in listOf("active_connections", "pending_cleanup_connections", "untracked_cleanup_connections")) require(forward.strictLong(key) <= 0xffffffffL)
                forward.strictLong("accepted_connections")
                require(forward.has("last_error") && (forward.isNull("last_error") || forward.get("last_error") is String))
            }
            val close = value.nullableObject("close")
            val udpClose = if (value.has("udp_close")) value.nullableObject("udp_close") else null
            if (transport == "udp") require(close == null) else require(udpClose == null)
            if (udpClose != null) validateUdpClose(udpClose, forward)
            if (close != null) {
                require(close.getString("forward_id").let { it.isNotBlank() && it.length <= 256 })
                if (forward != null) require(close.getString("forward_id") == forward.getString("id"))
                require(close.get("local_closed") is Boolean && close.get("remote_confirmed") is Boolean)
                require(close.strictLong("untracked_cleanup_connections") <= 0xffffffffL)
                val pending = close.getJSONArray("pending_connections")
                require(pending.length() <= 4096)
                val sessions = mutableSetOf<String>()
                for (index in 0 until pending.length()) {
                    val child = pending.getJSONObject(index)
                    require(child.getString("forward_id").let { it.isNotBlank() && it.length <= 256 })
                    require(child.getString("session_id").let { it.isNotBlank() && it.length <= 256 && sessions.add(it) })
                    require(child.get("local_closed") is Boolean)
                }
            }
            if (entry.has("forward_id")) require(entry.getString("forward_id") ==
                (forward?.getString("id") ?: udpClose?.getString("forward_id") ?: close?.getString("forward_id")))
            if (phase == "open") require(forward != null && value.getBoolean("provider_current"))
            if (phase in setOf("closed", "failed", "cancelled")) require(terminal(value))
            require(value.has("error") && (value.isNull("error") || value.get("error") is String))
        }
        private fun validateUdpClose(close: JSONObject, forward: JSONObject?) {
            require(close.keys().asSequence().toSet() == setOf("forward_id", "local_listener_joined", "local_workers_joined",
                "local_session_closes_accepted", "rejected_admissions", "remote_socket_join", "pending_associations", "untracked_cleanup_associations", "last_error"))
            fun opaque(value: String) { require(value.isNotEmpty() && value.toByteArray(Charsets.UTF_8).size <= 256) }
            opaque(close.getString("forward_id"))
            if (forward != null) require(close.getString("forward_id") == forward.getString("id"))
            for (key in listOf("local_listener_joined", "local_workers_joined", "local_session_closes_accepted")) require(close.get(key) is Boolean)
            require(close.get("remote_socket_join") == "not_observed")
            // Positively rejected admission never opened a session; this count is not cleanup evidence.
            close.strictLong("rejected_admissions")
            require(close.strictLong("untracked_cleanup_associations") <= 0xffffffffL)
            require(close.has("last_error") && (close.isNull("last_error") || close.get("last_error") is String))
            val pending = close.getJSONArray("pending_associations")
            require(pending.length() <= 32)
            if (close.getBoolean("local_session_closes_accepted")) require(pending.length() == 0 && close.strictLong("untracked_cleanup_associations") == 0L)
            val associations = mutableSetOf<String>()
            val operations = mutableSetOf<String>()
            val sessions = mutableSetOf<String>()
            for (index in 0 until pending.length()) {
                val child = pending.getJSONObject(index)
                require(child.keys().asSequence().toSet() == setOf("association_id", "operation_id", "session_id"))
                val association = child.getString("association_id"); opaque(association); require(associations.add(association))
                val operation = child.getJSONObject("operation_id")
                require(operation.keys().asSequence().toSet() == setOf("namespace", "sequence"))
                val namespace = operation.getString("namespace")
                require(Regex("[0-9a-f]{32}").matches(namespace))
                val sequence = operation.strictLong("sequence"); require(sequence > 0)
                require(operations.add("$namespace:$sequence"))
                if (!child.isNull("session_id")) {
                    val session = child.getString("session_id"); opaque(session); require(sessions.add(session))
                }
            }
        }
        private fun same(a: JSONObject, b: JSONObject): Boolean {
            val keys = a.keys().asSequence().toSet()
            return keys == b.keys().asSequence().toSet() && keys.all { key ->
                val left = a.get(key); val right = b.get(key)
                when {
                    left is JSONObject && right is JSONObject -> same(left, right)
                    left is Number && right is Number -> left.toString() == right.toString()
                    else -> left == right
                }
            }
        }
    }
}

private fun JSONObject.strictLong(key: String): Long {
    val value = get(key)
    require(value is Long || value is Int)
    return (value as Number).toLong().also { require(it >= 0) }
}
private fun JSONObject.nullableObject(key: String): JSONObject? {
    require(has(key))
    return if (isNull(key)) null else getJSONObject(key)
}
private fun JSONObject.entries(): List<JSONObject> = getJSONArray("entries").let { values ->
    List(values.length()) { values.getJSONObject(it) }
}
