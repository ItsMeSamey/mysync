package com.smallthingz.centeralsync

import android.os.SystemClock
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** Calls an already authenticated Binder or embedded bridge, never an endpoint supplied by a caller. */
class NativeFolderSessionFactory(
    private val invoke: (NativeFolderExecutionBinding, String, JSONObject) -> String,
    private val retire: (String, String?) -> Unit,
) : NativeFolderExecutionFactory {
    override fun open(binding: NativeFolderExecutionBinding): NativeFolderExecution? {
        val session = UUID.randomUUID().toString().replace("-", "")
        var reservation: String? = null
        try {
            val reserved = JSONObject(invoke(binding, session, JSONObject().put("action", "reserve")))
            if (reserved.keys().asSequence().toSet() == setOf("reporting_unavailable") &&
                reserved.getString("reporting_unavailable") == "native_folder_capacity") return null
            require(reserved.keys().asSequence().toSet() == setOf("reserved", "reservation") && reserved.getBoolean("reserved"))
            reservation = reserved.getString("reservation").also { require(Regex("[0-9a-f]{32}").matches(it)) }
            val opened = JSONObject(invoke(binding, session, JSONObject().put("action", "open").put("reservation", reservation)))
            require(opened.keys().asSequence().toSet() == setOf("account", "provider_instance"))
            val provider = opened.getString("provider_instance")
            check(opened.getString("account") == binding.accountId && provider.isNotBlank())
            val retained = Session(binding, session, provider, checkNotNull(reservation), invoke, retire)
            try {
                if (!retained.attach()) { retained.close(); return null }
            } catch (failure: Exception) { retained.close(); throw failure }
            return retained
        } catch (failure: Exception) {
            try { retire(session, reservation) } catch (retirement: Exception) { failure.addSuppressed(retirement) }
            throw failure
        }
    }

    private class Session(val binding: NativeFolderExecutionBinding, val id: String, val provider: String, val reservation: String,
        val invoke: (NativeFolderExecutionBinding, String, JSONObject) -> String,
        val retire: (String, String?) -> Unit) : NativeFolderExecution {
        @Volatile private var closed = false
        private var active = false
        private var actionCheckTargets = emptySet<NativeFolderPeerTarget>()
        private fun bundle() = JSONObject().put("app_id", binding.bundle.appId).put("set_id", binding.bundle.setId)
            .put("public_keys", JSONArray(listOf(binding.bundle.filesPublicKey, binding.bundle.manifestPublicKey, binding.bundle.entriesPublicKey)))
        private fun descriptor() = JSONObject().put("account_public_key", binding.accountId).put("provider_instance", provider)
            .put("attachment_incarnation", binding.attachmentIncarnation).put("bundle", bundle()).put("mode", binding.mode.wireName)
        private fun command(operation: String) = JSONObject().put("operation", operation)
            .put("attachment_incarnation", binding.attachmentIncarnation)
        private fun exchange(command: JSONObject): JSONObject {
            check(!closed) { "The original folder execution session ended." }
            try {
                val reply = JSONObject(invoke(binding, id, JSONObject().put("action", "command").put("reservation", reservation).put("command", command)))
                require(reply.keys().asSequence().toSet() == setOf("response", "retired"))
                if (reply.getBoolean("retired")) {
                    close()
                    if (binding.mode.publishes && command.getString("operation") == "attach" &&
                        reply.opt("retired") == true && isScopeRejection(reply.optJSONObject("response"))) {
                        error("For ${binding.mode.label}, enable Read contents and Change or delete contents " +
                            "for this folder in ${BuildConfig.CENTERAL_PROVIDER_NAME}, or select Receive only in ${BuildConfig.APP_DISPLAY_NAME}.")
                    }
                    error("The original folder execution admission ended.")
                }
                check(!closed) { "The original folder execution ended during the operation." }
                return reply.getJSONObject("response")
            } catch (failure: Exception) { close(); throw failure }
        }
        private fun applied(command: JSONObject) {
            check(exchange(command).getString("result") == "applied") { "The original folder execution was rejected." }
        }
        fun attach(): Boolean {
            val response = exchange(JSONObject().put("operation", "attach").put("binding", descriptor()))
            if (response.optString("result") == "error" && response.optJSONObject("data")?.optString("code") == "native_folder_capacity") return false
            check(response.getString("result") == "applied") { "The original folder execution was rejected." }
            return true
        }
        @Synchronized override fun begin(): NativeFolderRun {
            check(!active && !closed)
            applied(command("begin"))
            active = true
            return object : NativeFolderRun {
                private var finished = false
                override fun request(requestJson: String): String = synchronized(this@Session) {
                    check(active && !finished)
                    exchange(command("request").put("request", JSONObject(requestJson))).toString()
                }
                override fun finish(completed: ManagedFolderRunCompletion?): Boolean = synchronized(this@Session) {
                    check(active && !finished)
                    finished = true
                    try {
                        val value = completed?.takeIf { it.bundle == binding.bundle && it.mode == binding.mode }
                        applied(command("complete").put("completion", value?.let {
                            JSONObject().put("bundle", bundle()).put("mode", it.mode.wireName)
                                .put("checkpoint", checkpoint(it.checkpointHex)).put("logical_entries", it.logicalEntries)
                                .put("uploaded", it.uploaded).put("downloaded", it.downloaded)
                                .put("deleted_local", it.deletedLocal).put("deleted_remote", it.deletedRemote)
                                .put("conflicts", it.conflicts).put("preserved_local", it.preservedLocal)
                        } ?: JSONObject.NULL))
                        value != null
                    } finally { active = false }
                }
                override fun cancel() {
                    // Retire admission synchronously; the repository still owns actual SAF cleanup.
                    close()
                    synchronized(this@Session) { finished = true; active = false }
                }
            }
        }
        @Synchronized override fun targets(): List<NativeFolderPeerTarget> {
            check(!active)
            actionCheckTargets = emptySet()
            val response = exchange(command("targets"))
            check(response.getString("result") == "native_folder_targets")
            val actionCapability = response.opt("native_folder_action_checks_v1")
            require(actionCapability == null || actionCapability is Boolean)
            val actionChecks = actionCapability == true
            val rows = response.getJSONArray("data")
            require(rows.length() <= 64)
            return (0 until rows.length()).map { index -> parseTarget(rows.getJSONObject(index)) }
                .also {
                    require(it.distinct().size == it.size)
                    if (actionChecks) actionCheckTargets = it.toSet()
                }
        }
        @Synchronized override fun check(target: NativeFolderPeerTarget): NativeCompletedDetails {
            check(!active)
            val withActions = target in actionCheckTargets
            val response = exchange(command(if (withActions) "check_with_actions" else "check")
                .put("target", JSONObject().put("account_public_key", target.accountPublicKey)
                    .put("device_id", target.deviceId).put("generation", target.generation)))
            check(response.getString("result") == if (withActions) "native_folder_action_check" else "native_folder_check")
            require(response.keys().asSequence().toSet() == setOf("result", "data"))
            val payload = response.getJSONObject("data")
            if (withActions) require(payload.keys().asSequence().toSet() == setOf("report", "action_counts"))
            val actions = if (withActions && !payload.isNull("action_counts")) {
                val row = payload.getJSONObject("action_counts")
                require(row.keys().asSequence().toSet() == setOf("handled", "planned"))
                NativePeerActionCounts(count(row, "handled"), count(row, "planned"))
            } else null
            val data = if (withActions) payload.getJSONObject("report") else payload
            require(data.keys().asSequence().toSet() == setOf("attachment_incarnation", "bundle", "target", "local", "local_age_ms", "peer", "query_elapsed_ms"))
            require(data.getString("attachment_incarnation") == binding.attachmentIncarnation && parseTarget(data.getJSONObject("target")) == target)
            requireBundle(data.getJSONObject("bundle"))
            val now = SystemClock.elapsedRealtime()
            val local = data.optJSONObject("local")?.let(::view)
            require((local == null) == data.isNull("local_age_ms"))
            val localAge = if (local == null) null else data.getLong("local_age_ms").also { require(it in 0..now) }
            val elapsed = data.getLong("query_elapsed_ms").also { require(it >= 0) }
            val peer = data.getJSONObject("peer")
            val status = peer.getString("status")
            val peerKeys = when (status) {
                "completed" -> setOf("status", "view", "peer_age_ms")
                "running" -> setOf("status", "peer_age_ms")
                "unavailable" -> setOf("status", "reason")
                else -> error("Unknown completed-view response")
            }
            require(peer.keys().asSequence().toSet() == peerKeys)
            val remote = when (status) {
                "completed" -> view(peer.getJSONObject("view"))
                "running", "unavailable" -> null
                else -> error("Unknown completed-view response")
            }
            val age = if (peer.has("peer_age_ms")) peer.getLong("peer_age_ms").also { require(it >= 0) } else 0L
            return NativeCompletedDetails(local, localAge?.let { now - it }, listOf(NativePeerCompletedView(
                target.accountPublicKey, target.deviceId, "Device ${target.deviceId.take(12)}", remote, age, elapsed, now,
                runningWhenChecked = status == "running", actionCounts = actions)))
        }
        private fun requireBundle(value: JSONObject) {
            require(value.keys().asSequence().toSet() == setOf("app_id", "set_id", "public_keys"))
            require(value.getString("app_id") == binding.bundle.appId && value.getString("set_id") == binding.bundle.setId)
            val keys = value.getJSONArray("public_keys")
            require(keys.length() == 3 && (0..2).map(keys::getString) == listOf(binding.bundle.filesPublicKey,
                binding.bundle.manifestPublicKey, binding.bundle.entriesPublicKey))
        }
        private fun view(value: JSONObject): NativeCompletedView {
            require(value.keys().asSequence().toSet() == setOf("bundle", "schema", "mode", "checkpoint", "logical_entries"))
            requireBundle(value.getJSONObject("bundle"))
            val bytes = value.getJSONArray("checkpoint")
            require(bytes.length() == 32)
            val hex = (0 until 32).joinToString("") { index ->
                val byte = bytes.getInt(index).also { require(it in 0..255) }; "%02x".format(byte)
            }
            return NativeCompletedView(binding.bundle, value.getInt("schema"), SyncMode.fromJson(value), hex,
                value.getLong("logical_entries")).also { require(it.valid()) }
        }
        override fun close() {
            if (closed) return
            closed = true
            retire(id, reservation) // Independent fence; never waits for the dispatch monitor or claims a worker join.
        }
        companion object {
            private fun isScopeRejection(response: JSONObject?): Boolean {
                val data = response?.optJSONObject("data") ?: return false
                return response.keys().asSequence().toSet() == setOf("result", "data") && response.opt("result") == "error" &&
                    data.keys().asSequence().toSet() == setOf("code", "message") && data.opt("code") == "native_scope" &&
                    data.opt("message") is String
            }
            private fun count(value: JSONObject, key: String): Long = when (val raw = value.get(key)) {
                is Int -> raw.toLong()
                is Long -> raw
                else -> error("Invalid folder action count")
            }
            private fun parseTarget(value: JSONObject): NativeFolderPeerTarget {
                require(value.keys().asSequence().toSet() == setOf("account_public_key", "device_id", "generation"))
                return NativeFolderPeerTarget(value.getString("account_public_key"), value.getString("device_id"), value.getLong("generation"))
            }
            private fun checkpoint(value: String): JSONArray {
                require(Regex("[0-9a-f]{64}").matches(value))
                return JSONArray((0 until 32).map { value.substring(it * 2, it * 2 + 2).toInt(16) })
            }
        }
    }
}
