package com.smallthingz.centeralsync

import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

// Serialize acquiring/persisting picker ownership with release after a set is removed.
internal val folderGrantLock = Any()

internal data class PendingFolderOperation(
    val name: String,
    val groups: Set<String>,
    val attach: AvailableSet?,
    val accountId: String? = null,
    val mode: SyncMode = SyncMode.SendReceive,
) {
    fun json() = JSONObject().put("operation", if (attach == null) "create" else "attach")
        .put("name", name).put("groups", JSONArray(groups.sorted()))
        .put("mode", mode.wireName)
        .apply { accountId?.let { put("account_id", it) } }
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
            val accountId = if (json.has("account_id")) checkedAccountId(json.getString("account_id")) else null
            val attach = if (operation == "attach") {
                val id = json.get("id")
                val attachName = json.get("attach_name")
                require(id is String && validSetId(id) && attachName is String) { "Missing pending attach identity" }
                AvailableSet(id, attachName, accountId)
            } else {
                require(!json.has("id") && !json.has("attach_name")) { "Unexpected identity for pending create" }
                null
            }
            val mode = SyncMode.fromJson(json)
            require(attach != null || mode != SyncMode.ReceiveOnly) { "Receive-only folders must attach an existing sync space" }
            return PendingFolderOperation(name, groups.toSet(), attach, accountId, mode)
        }
    }
}

internal data class FolderSelection(val operation: PendingFolderOperation, val tree: Uri)

// The durable journal owns only modes acquired by this picker attempt. Repository
// entry points also hold operationMutex, then folderGrantLock, while checking owners.
internal class PendingFolderPicker(
    private val prefs: SharedPreferences,
    private val validateRoot: (Uri) -> Unit = {},
    private val prepareRoot: (Uri) -> Unit = {},
) {
    private val key = "pending_folder_picker"
    private val modes = android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION or
        android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION

    fun begin(operation: PendingFolderOperation, preparationId: String = UUID.randomUUID().toString()) = synchronized(folderGrantLock) {
        require(preparationId.isNotBlank() && preparationId.length <= 160) { "Invalid folder preparation identity" }
        PendingFolderOperation.parse(operation.json())
        checkedAccountId(operation.accountId)
        check(operation.attach == null || operation.attach.accountId == operation.accountId) {
            "The selected sync space belongs to another account. Refresh and choose it again."
        }
        check(prefs.getString(key, null) == null) { "A folder selection is already pending" }
        save(operation.json().put("preparation_id", preparationId).toString())
    }

    // The ActivityResult is consumed before a coroutine can obtain repository
    // ownership. Retain its exact result first, without querying/taking any grant.
    fun receiveResult(tree: Uri) = synchronized(folderGrantLock) {
        val json = saved() ?: error("Folder selection has no saved create or attach intent; choose the folder again")
        PendingFolderOperation.parse(json)
        validateTree(tree)
        check(!json.has("uri") && !json.has("grant_journal")) { "Folder selection was already received" }
        save(json.put("uri", tree.toString()).put("grant_journal",
            JSONObject().put("version", 1).put("state", "received")).toString())
    }

    fun recordResult(tree: Uri, grants: FolderGrantAccess) = synchronized(folderGrantLock) {
        val json = saved() ?: error("Folder selection has no saved create or attach intent; choose the folder again")
        if (!json.has("uri")) receiveResult(tree)
        else check(tree(json) == tree && journal(json, tree)?.getString("state") == "received") {
            "Folder selection was already received"
        }
        selection(grants)
    }

    fun selection(grants: FolderGrantAccess): FolderSelection? = synchronized(folderGrantLock) {
        val json = saved() ?: return@synchronized null
        val operation = PendingFolderOperation.parse(json)
        if (!json.has("uri")) {
            check(!json.has("grant_journal")) { "Cannot verify pending folder access ownership" }
            return@synchronized null
        }
        val tree = tree(json)
        val journal = journal(json, tree)
        if (journal?.getString("state") == "cancelled") return@synchronized null
        prepareRoot(tree)
        if (journal != null) {
            if (journal.getString("state") == "received") {
                val before = currentGrants(tree, grants)
                journal.put("before", JSONArray().apply {
                    before.forEach { (uri, flags) -> put(JSONObject().put("uri", uri).put("modes", flags)) }
                }).put("state", "acquiring")
                // Baseline ownership is durable before any acquisition side effect.
                save(json.put("grant_journal", journal).toString())
                if (before[tree.toString()] != modes) grants.take(tree, modes)
            }
            if (journal.getString("state") == "acquiring") {
                // A take may have succeeded before a crash or failed final commit.
                check(hasAccess(tree, grants)) { "Folder access was not acquired. Cancel the selection and choose the folder again." }
            }
        }
        // Provider ancestry checks need the ordinary picker grant to be persisted.
        // Refusal leaves its acquisition journal available for exact-mode cleanup.
        validateRoot(tree)
        if (journal?.getString("state") == "acquiring") {
            save(json.put("grant_journal", journal.put("state", "ready")).toString())
        }
        FolderSelection(operation, tree)
    }

    // Persist the user's intent before a composition-scoped cleanup can suspend.
    // This does no Android grant query/release and never takes operationMutex.
    fun requestCancel() = synchronized(folderGrantLock) {
        val json = saved() ?: return@synchronized
        PendingFolderOperation.parse(json)
        if (!json.has("uri")) {
            check(!json.has("grant_journal")) { "Cannot verify pending folder access ownership" }
            save(null)
            return@synchronized
        }
        val tree = tree(json)
        val journal = journal(json, tree)
        if (journal == null) save(null) // Legacy ownership is unknown; retain its grant.
        else if (journal.getString("state") != "cancelled") {
            save(json.put("grant_journal", journal.put("state", "cancelled")).toString())
        }
    }

    fun resume(grants: FolderGrantAccess, owned: (Uri) -> Boolean): FolderSelection? = synchronized(folderGrantLock) {
        val json = saved()
        if (json != null && json.has("uri") && journal(json, tree(json))?.getString("state") == "cancelled") {
            settle(grants, owned)
            null
        } else selection(grants)
    }

    fun cancel(grants: FolderGrantAccess, owned: (Uri) -> Boolean) = synchronized(folderGrantLock) {
        settle(grants, owned)
    }

    fun adopt(grants: FolderGrantAccess, owned: (Uri) -> Boolean) = synchronized(folderGrantLock) {
        // An existing attachment can win an ID race at a different tree. Settle
        // unused acquired modes there instead of silently abandoning their owner.
        settle(grants, owned)
    }

    private fun settle(grants: FolderGrantAccess, owned: (Uri) -> Boolean) {
        val json = saved() ?: return
        PendingFolderOperation.parse(json)
        if (!json.has("uri")) {
            check(!json.has("grant_journal")) { "Cannot verify pending folder access ownership" }
            save(null)
            return
        }
        val tree = tree(json)
        val journal = journal(json, tree)
        if (journal == null) {
            // Legacy selections have no pre-acquisition proof. Never infer that
            // their already-held grant was acquired by this attempt.
            save(null)
            return
        }
        if (journal.getString("state") != "cancelled") {
            save(json.put("grant_journal", journal.put("state", "cancelled")).toString())
        }
        // This nonconsumable marker remains durable if release or final clear fails.
        if (journal.has("before") && !owned(tree)) {
            val before = before(journal, tree)
            currentGrants(tree, grants).forEach { (value, actualModes) ->
                val acquired = actualModes and (before[value] ?: 0).inv() and modes
                if (acquired != 0) grants.release(Uri.parse(value), acquired)
            }
        }
        save(null)
    }

    // UI status only: SharedPreferences is thread-safe; do not wait for grant I/O.
    // Mutations and authoritative ownership checks still hold folderGrantLock.
    fun hasPending() = prefs.contains(key)

    // Only an owned repository transaction may use this as an authoritative snapshot.
    fun retainedRoot(): Uri? = synchronized(folderGrantLock) {
        val json = saved() ?: return@synchronized null
        PendingFolderOperation.parse(json)
        if (!json.has("uri")) {
            check(!json.has("grant_journal")) { "Cannot verify pending folder access ownership" }
            null
        } else tree(json).also { journal(json, it) }
    }

    fun ownsPreparation(preparationId: String) = synchronized(folderGrantLock) {
        require(preparationId.isNotBlank() && preparationId.length <= 160) { "Invalid folder preparation identity" }
        saved()?.opt("preparation_id") == preparationId
    }

    private fun saved(): JSONObject? = prefs.getString(key, null)?.let(::JSONObject)

    private fun tree(json: JSONObject): Uri {
        val value = json.get("uri")
        require(value is String) { "Invalid saved folder result" }
        return Uri.parse(value).also(::validateTree)
    }

    private fun journal(json: JSONObject, tree: Uri): JSONObject? {
        if (!json.has("grant_journal")) return null
        val journal = json.getJSONObject("grant_journal")
        require(journal.get("version") == 1 && journal.getString("state") in setOf("received", "acquiring", "ready", "cancelled")) {
            "Cannot verify pending folder access ownership"
        }
        if (journal.getString("state") == "received") {
            require(!journal.has("before")) { "Cannot verify unacquired folder access ownership" }
        } else if (journal.getString("state") != "cancelled" || journal.has("before")) {
            before(journal, tree)
        }
        return journal
    }

    private fun before(journal: JSONObject, tree: Uri): Map<String, Int> {
        val result = linkedMapOf<String, Int>()
        val values = journal.getJSONArray("before")
        for (index in 0 until values.length()) {
            val row = values.getJSONObject(index)
            val value = row.get("uri")
            val flags = row.get("modes")
            require(value is String && flags is Int && flags in 1..modes &&
                identity(Uri.parse(value)) == identity(tree) && !result.containsKey(value)) {
                "Cannot verify pending folder access ownership"
            }
            result[value] = flags
        }
        return result
    }

    private fun currentGrants(tree: Uri, grants: FolderGrantAccess): Map<String, Int> {
        val selected = identity(tree)
        val result = linkedMapOf<String, Int>()
        grants.persisted().forEach { (uri, flags) ->
            if (runCatching { identity(uri) }.getOrNull() == selected) {
                require(flags in 1..modes) { "Cannot verify current folder access modes" }
                val value = uri.toString()
                require(!result.containsKey(value)) { "Cannot verify duplicate folder access" }
                result[value] = flags
            }
        }
        return result
    }

    private fun hasAccess(tree: Uri, grants: FolderGrantAccess) =
        currentGrants(tree, grants)[tree.toString()] == modes

    private fun identity(tree: Uri): Pair<String, String> {
        validateTree(tree)
        return tree.authority!! to DocumentsContract.getTreeDocumentId(tree)
    }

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
