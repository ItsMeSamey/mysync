package com.smallthingz.centeral

import org.json.JSONObject

internal data class LocalResourceChoice(
    val label: String,
    val resources: List<LocalResourceGrant>,
    val typeLabel: String = "Resource",
    val folderId: String? = null,
)

private fun localResourceType(kind: String): String = when (kind) {
    "key_value" -> "Key-value data"
    "append_only_log" -> "Append-only log"
    "hyperdrive" -> "Files"
    "blob_store" -> "Blob storage"
    else -> "Resource"
}

/** Built only from a fresh internal Provider snapshot; folder choices retain the real three keys. */
internal fun localResourceChoices(snapshot: JSONObject, packageName: String): List<LocalResourceChoice> {
    val all = snapshot.getJSONArray("resources")
    val rows = (0 until all.length()).map { all.getJSONObject(it) }.filter {
        it.getJSONObject("key").getString("app_id") == packageName
    }
    val consumed = mutableSetOf<String>()
    val choices = mutableListOf<LocalResourceChoice>()
    fun grant(row: JSONObject): LocalResourceGrant = LocalResourceGrant(
        row.getJSONObject("key").getString("resource_id"), row.getString("public_key"), read = true, write = false, share = false)
    val grouped = rows.groupBy { it.optJSONObject("metadata")?.optString("centeralsync.set_id") }
    for ((setId, members) in grouped) {
        if (setId == null || !localPermissionHex(setId, 32)) continue
        val expected = mapOf("sync/$setId/files" to "hyperdrive", "sync/$setId/manifest" to "key_value", "sync/$setId/entries" to "append_only_log")
        if (members.size == 3 && members.map { it.getJSONObject("key").getString("resource_id") }.toSet() == expected.keys &&
            members.all { expected[it.getJSONObject("key").getString("resource_id")] == it.getString("kind") &&
                it.optJSONObject("metadata")?.optString("centeralsync.alpha") == "true" }) {
            val label = members.first().optJSONObject("metadata")?.optString("centeralsync.name").orEmpty().ifBlank { "Shared folder" }
            choices += LocalResourceChoice(label, members.map(::grant), "Folder sync", folderId = setId)
            consumed += expected.keys
        }
    }
    for (row in rows) {
        val resource = grant(row)
        if (resource.resourceId !in consumed) choices += LocalResourceChoice(
            row.optString("display_name").ifBlank { "Resource" }, listOf(resource), localResourceType(row.optString("kind")),
        )
    }
    check(choices.flatMap { it.resources }.map { it.resourceId }.distinct().size == rows.size) { "The resource snapshot contains duplicate identities." }
    return choices
}
