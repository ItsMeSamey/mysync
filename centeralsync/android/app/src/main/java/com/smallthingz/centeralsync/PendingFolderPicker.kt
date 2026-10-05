package com.smallthingz.centeralsync

import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONArray
import org.json.JSONObject

internal data class PendingFolderOperation(val name: String, val groups: Set<String>, val attach: AvailableSet?) {
    fun json() = JSONObject().put("operation", if (attach == null) "create" else "attach")
        .put("name", name).put("groups", JSONArray(groups.sorted()))
        .apply { attach?.let { put("id", it.id).put("attach_name", it.name) } }

    companion object {
        fun parse(json: JSONObject): PendingFolderOperation {
            val operation = json.get("operation")
            require(operation == "create" || operation == "attach") { "Unknown pending folder operation" }
            val name = json.get("name")
            require(name is String) { "Missing pending folder name" }
            val groupArray = json.getJSONArray("groups")
            val groups = (0 until groupArray.length()).map {
                val value = groupArray.get(it)
                require(value is String && value.isNotEmpty()) { "Invalid pending folder groups" }
                value
            }
            require(groups.distinct().size == groups.size) { "Duplicate pending folder group" }
            val attach = if (operation == "attach") {
                val id = json.get("id")
                val attachName = json.get("attach_name")
                require(id is String && validSetId(id) && attachName is String) { "Missing pending attach identity" }
                AvailableSet(id, attachName)
            } else {
                require(!json.has("id") && !json.has("attach_name")) { "Unexpected identity for pending create" }
                null
            }
            return PendingFolderOperation(name, groups.toSet(), attach)
        }
    }
}

internal data class FolderSelection(val operation: PendingFolderOperation, val tree: Uri)

// The launcher lives outside the permission gate. Its durable intent/result survives
// activity recreation and waits for authorization before any repository operation.
internal class PendingFolderPicker(private val prefs: SharedPreferences) {
    private val key = "pending_folder_picker"

    fun begin(operation: PendingFolderOperation) {
        PendingFolderOperation.parse(operation.json())
        check(prefs.getString(key, null) == null) { "A folder selection is already pending" }
        save(operation.json().toString())
    }

    fun recordResult(tree: Uri?, takeGrant: (Uri) -> Unit) {
        if (tree == null) { clear(); return }
        val json = prefs.getString(key, null)?.let(::JSONObject)
            ?: error("Folder selection has no saved create or attach intent; choose the folder again")
        PendingFolderOperation.parse(json)
        validateTree(tree)
        check(!json.has("uri")) { "Folder selection was already received" }
        takeGrant(tree)
        save(json.put("uri", tree.toString()).toString())
    }

    fun selection(): FolderSelection? {
        val json = prefs.getString(key, null)?.let(::JSONObject) ?: return null
        val operation = PendingFolderOperation.parse(json)
        if (!json.has("uri")) return null
        val value = json.get("uri")
        require(value is String) { "Invalid saved folder result" }
        val tree = Uri.parse(value)
        validateTree(tree)
        return FolderSelection(operation, tree)
    }

    fun clear() = save(null)

    fun hasPending() = prefs.contains(key)

    private fun validateTree(tree: Uri) {
        require(tree.scheme == "content" && !tree.authority.isNullOrBlank() && DocumentsContract.isTreeUri(tree)) {
            "Folder result has no valid document provider authority"
        }
        require(DocumentsContract.getTreeDocumentId(tree).isNotEmpty()) { "Folder result has no tree identity" }
    }

    private fun save(value: String?) {
        val previous = prefs.getString(key, null)
        val editor = prefs.edit()
        if (value == null) editor.remove(key) else editor.putString(key, value)
        if (editor.commit()) return
        val restore = prefs.edit()
        if (previous == null) restore.remove(key) else restore.putString(key, previous)
        restore.commit()
        error("Cannot save folder selection state. Check saved folders before retrying.")
    }
}
