package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject

internal const val FOLDER_SYNC_NOTICE_KEY = "folder_sync_notice"

/** Only positively classified folder-local failures carry removal authority. */
internal data class FolderSyncIssue(val setId: String, val kind: String, val name: String, val detail: String) {
    init {
        require(validSetId(setId)) { "Invalid folder sync status identity" }
        require(kind in setOf("local_read", "remote_unavailable", "account_required", "other_account")) { "Unknown folder sync status" }
    }
    fun line(): String {
        val recovery = if (kind == "local_read") {
            "\nCheck that this folder is available, then retry. If Android access was removed, " +
                "use Add folder and select the same folder again. Your files and saved sync space are kept."
        } else ""
        return "$name (Space ID: $setId): $detail$recovery"
    }
}

internal data class FolderSyncNotice(val completed: Int?, val issues: List<FolderSyncIssue>) {
    init {
        require(completed == null || completed >= 0)
        require(issues.isNotEmpty() && issues.size <= 4096)
        require(issues.map { it.setId }.toSet().size == issues.size)
    }

    fun text(): String {
        if (completed == null && issues.size == 1) return issues.single().line()
        val completedText = when (completed) {
            0 -> "No folders were synced."
            1 -> "Completed sync for 1 folder."
            else -> "Completed sync for $completed folders."
        }
        val accountIssues = issues.filter { it.kind == "account_required" || it.kind == "other_account" }
        val readIssues = issues.filter { it.kind == "local_read" }
        val remoteIssues = issues.filter { it.kind == "remote_unavailable" }
        val notices = buildList {
            if (accountIssues.isNotEmpty()) add("These folders were kept unchanged:\n${accountIssues.joinToString("\n") { it.line() }}")
            if (readIssues.isNotEmpty()) add("These folders could not be read and were not synced:\n${readIssues.joinToString("\n") { it.line() }}")
            if (remoteIssues.isNotEmpty()) add("These sync spaces are unavailable and were not synced:\n${remoteIssues.joinToString("\n") { it.line() }}")
        }
        return if (completed == null) notices.joinToString("\n")
            else "$completedText ${notices.joinToString("\n")}"
    }

    fun json(): String = JSONObject().put("version", 1)
        .put("completed", completed ?: JSONObject.NULL)
        .put("issues", JSONArray(issues.map {
            JSONObject().put("set_id", it.setId).put("kind", it.kind).put("name", it.name).put("detail", it.detail)
        })).toString().also { require(it.length <= MAX_RECORD_CHARS) { "Folder sync status is too large" } }

    companion object {
        private const val MAX_RECORD_CHARS = 1024 * 1024
        fun parse(raw: String): FolderSyncNotice {
            require(raw.length <= MAX_RECORD_CHARS) { "Folder sync status is too large" }
            val json = JSONObject(raw)
            require(json.get("version") == 1) { "Unsupported folder sync status" }
            val completedValue = json.get("completed")
            require(completedValue === JSONObject.NULL || completedValue is Int)
            val rows = json.getJSONArray("issues")
            require(rows.length() in 1..4096)
            val issues = (0 until rows.length()).map { index ->
                val row = rows.getJSONObject(index)
                fun string(key: String): String = row.get(key).let {
                    require(it is String) { "Invalid folder sync status field" }; it
                }
                FolderSyncIssue(string("set_id"), string("kind"), string("name"), string("detail"))
            }
            return FolderSyncNotice(if (completedValue === JSONObject.NULL) null else completedValue as Int, issues)
        }
    }
}
