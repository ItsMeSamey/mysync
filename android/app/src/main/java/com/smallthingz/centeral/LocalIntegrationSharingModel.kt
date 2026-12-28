package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject

internal enum class LocalSharingAction(val wire: String, val title: String) {
    Share("share", "Share with this group"),
    Unshare("unshare", "Remove this group's access"),
}

internal data class LocalSharingResource(val resourceId: String, val expectedPublicKey: String) {
    init {
        require(localOpaqueId(resourceId))
        require(localPermissionHex(expectedPublicKey, 64))
    }
    fun json(): JSONObject = JSONObject().put("resource_id", resourceId).put("expected_public_key", expectedPublicKey)
}

/** No content or membership rights; only one exact conditional bundle action at this revision. */
internal data class LocalSharingApproval(
    val groupId: String,
    val expectedGroupRevision: String,
    val action: LocalSharingAction,
    val resources: List<LocalSharingResource>,
) {
    init {
        require(localOpaqueId(groupId))
        require(expectedGroupRevision.isNotEmpty() && expectedGroupRevision.toByteArray(Charsets.UTF_8).size <= 256)
        require(resources.size in 1..4096 && resources.map { it.resourceId }.distinct().size == resources.size)
    }
    fun normalized(): LocalSharingApproval = copy(resources = resources.sortedBy { it.resourceId })
    fun json(): JSONObject = JSONObject().put("group_id", groupId).put("expected_group_revision", expectedGroupRevision)
        .put("action", action.wire).put("resources", JSONArray(resources.map { it.json() }))
    fun matches(request: JSONObject): Boolean = runCatching {
        val expectedOperation = if (action == LocalSharingAction.Share) "share_resources_if_current" else "unshare_resources_if_current"
        request.get("operation") == expectedOperation && request.get("group_id") == groupId &&
            request.get("expected_group_revision") == expectedGroupRevision &&
            parseResources(request.getJSONArray("resources")).sortedBy { it.resourceId } == normalized().resources
    }.getOrDefault(false)

    companion object {
        fun parse(row: JSONObject): LocalSharingApproval {
            require(row.keys().asSequence().toSet() == setOf("group_id", "expected_group_revision", "action", "resources"))
            return LocalSharingApproval(row.get("group_id") as String, row.get("expected_group_revision") as String,
                LocalSharingAction.entries.single { it.wire == row.get("action") }, parseResources(row.getJSONArray("resources")))
        }
        private fun parseResources(rows: JSONArray): List<LocalSharingResource> {
            require(rows.length() in 1..4096)
            val resources = (0 until rows.length()).map { index ->
                val row = rows.getJSONObject(index)
                require(row.keys().asSequence().toSet() == setOf("resource_id", "expected_public_key"))
                LocalSharingResource(row.get("resource_id") as String, row.get("expected_public_key") as String)
            }
            require(resources.map { it.resourceId }.distinct().size == resources.size)
            return resources
        }
    }
}
