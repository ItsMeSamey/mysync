package com.smallthingz.centeralsync

import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONObject

/** Historical local data result, never admission, live activity or remote delivery evidence. */
internal data class SyncLocalResult(
    val completedAtMs: Long,
    val outgoingChanges: Int,
    val incomingChanges: Int,
    val conflicts: Int,
    val mode: SyncMode,
    val providerGeneration: String?,
)

internal sealed interface SyncLocalResultView {
    data object NotRecorded : SyncLocalResultView
    data object Unavailable : SyncLocalResultView
    data class Recorded(val result: SyncLocalResult) : SyncLocalResultView
}

internal const val LOCAL_RESULT_PREFIX = "last_local_result."

internal object SyncLocalResultCodec {
    private val fields = setOf("version", "set_id", "account_id", "tree_authority", "tree_document_id",
        "completed_at_ms", "outgoing_changes", "incoming_changes", "conflicts", "mode", "provider_generation")

    private fun text(value: JSONObject, key: String): String {
        val text = value.get(key)
        require(text is String) { "Invalid saved result text" }
        return text
    }

    private fun integer(value: JSONObject, key: String): Long {
        val number = value.get(key)
        require(number is Int || number is Long) { "Invalid saved result integer" }
        return (number as Number).toLong().also { require(it >= 0) }
    }

    private fun tree(set: SyncSet): Pair<String, String> {
        val uri = Uri.parse(set.treeUri)
        require(uri.scheme == "content" && DocumentsContract.isTreeUri(uri) && !uri.authority.isNullOrBlank())
        return uri.authority!! to DocumentsContract.getTreeDocumentId(uri).also { require(it.isNotEmpty()) }
    }

    fun decode(raw: Any?, set: SyncSet): SyncLocalResultView {
        if (raw == null) return SyncLocalResultView.NotRecorded
        return try {
            require(raw is String)
            val value = JSONObject(raw)
            require(value.keys().asSequence().toSet() == fields && integer(value, "version") == 1L)
            val (authority, document) = tree(set)
            require(text(value, "set_id") == set.id && text(value, "account_id") == set.accountId)
            require(text(value, "tree_authority") == authority && text(value, "tree_document_id") == document)
            fun count(key: String) = integer(value, key).also { require(it <= Int.MAX_VALUE) }.toInt()
            val completed = integer(value, "completed_at_ms").also { require(it > 0) }
            val mode = SyncMode.entries.single { it.wireName == text(value, "mode") }
            val generation = if (value.isNull("provider_generation")) null
                else text(value, "provider_generation").also { require(it.isNotBlank()) }
            SyncLocalResultView.Recorded(SyncLocalResult(completed, count("outgoing_changes"), count("incoming_changes"),
                count("conflicts"), mode, generation))
        } catch (_: Exception) {
            // Unknown or malformed optional metadata never rewrites or hides the saved folder.
            SyncLocalResultView.Unavailable
        }
    }

    fun encode(set: SyncSet, report: SyncReport, completedAtMs: Long, generation: String?): String {
        require(completedAtMs > 0 && report.uploaded >= 0 && report.downloaded >= 0 && report.conflicts >= 0)
        val account = checkedAccountId(set.accountId)
        val (authority, document) = tree(set)
        require(generation == null || generation.isNotBlank())
        return JSONObject().put("version", 1).put("set_id", set.id).put("account_id", account)
            .put("tree_authority", authority).put("tree_document_id", document)
            .put("completed_at_ms", completedAtMs).put("outgoing_changes", report.uploaded)
            .put("incoming_changes", report.downloaded).put("conflicts", report.conflicts)
            .put("mode", set.mode.wireName).put("provider_generation", generation ?: JSONObject.NULL).toString()
    }
}
