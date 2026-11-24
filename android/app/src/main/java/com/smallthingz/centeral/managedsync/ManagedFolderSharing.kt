package com.smallthingz.centeral.managedsync

import com.smallthingz.centeral.PermissionGroup
import com.smallthingz.centeral.PermissionResourceKey
import com.smallthingz.centeral.permissionGroup
import org.json.JSONArray
import org.json.JSONObject

internal data class ManagedFolderAccess(
    val binding: ManagedNativeBinding,
    val folder: ManagedAttachment,
    val groups: List<PermissionGroup>,
) {
    fun count(group: PermissionGroup) = folder.request.intent.expectedBundle.count {
        PermissionResourceKey(it.key.appId, it.key.resourceId) in group.resources
    }
}

/** Kept in the process model; only this exact one-use review may be confirmed. */
internal data class ManagedFolderAccessReview(
    val access: ManagedFolderAccess,
    val group: PermissionGroup,
    val revision: String,
    val revoke: Boolean,
) {
    fun request(): JSONObject = JSONObject()
        .put("operation", if (revoke) "unshare_resources_if_current" else "share_resources_if_current")
        .put("group_id", group.id).put("expected_group_revision", revision)
        .put("resources", JSONArray().apply {
            access.folder.request.intent.expectedBundle.forEach {
                put(JSONObject().put("resource_id", it.key.resourceId).put("expected_public_key", it.publicKey))
            }
        })
}

internal fun managedFolderAccessEligible(binding: ManagedNativeBinding, row: ManagedAttachment): Boolean =
    row.request.intent.expectedAccount == binding.account && row.request.attachmentId == row.attachmentId &&
        row.request.selectedMode == row.mode && row.phase in setOf(ManagedLocalPhase.Active, ManagedLocalPhase.Paused) &&
        row.request.status in setOf(ManagedSyncStatus.Approved, ManagedSyncStatus.Paused, ManagedSyncStatus.Stopped)

/** Existing app-scoped SDK protocol only. The production caller owns runtime + account admission. */
internal class ManagedFolderAccessProtocol(private val send: (JSONObject) -> JSONObject) {
    private fun response(request: JSONObject, result: String): JSONObject {
        val reply = send(request)
        check(reply.optString("result") == result) { "Folder access could not be verified. Refresh and review it again." }
        return reply
    }
    private fun current(binding: ManagedNativeBinding, row: ManagedAttachment) {
        check(managedFolderAccessEligible(binding, row)) { "This folder needs recovery before its group access can be changed." }
        row.request.intent.validateFor(row.request.appId)
        val request = response(JSONObject().put("operation", "get_managed_folder_sync")
            .put("operation_id", row.request.operationId.toJson()), "managed_folder_sync_operation")
        check(ManagedSyncRequestRecord.fromJson(request.getJSONObject("data")) == row.request) {
            "The application folder request changed. Refresh and review again."
        }
        val resources = response(JSONObject().put("operation", "list_resources"), "resources").getJSONArray("data")
        val records = (0 until resources.length()).map { ManagedResourceRecord.fromJson(resources.getJSONObject(it)) }
        check(row.request.intent.expectedBundle.all { expected -> records.filter { it.key == expected.key }.singleOrNull() == expected }) {
            "The folder's complete resource identities changed. Refresh and review again."
        }
    }
    private fun groups(array: JSONArray): List<PermissionGroup> {
        val snapshot = JSONObject().put("groups", array)
        val ids = (0 until array.length()).map { array.getJSONObject(it).getString("id") }
        check(ids.distinct().size == ids.size)
        return ids.map { checkNotNull(snapshot.permissionGroup(it)) { "The group access snapshot is incomplete or ambiguous." } }
    }
    fun load(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedFolderAccess {
        current(binding, row)
        return ManagedFolderAccess(binding, row, groups(response(JSONObject().put("operation", "list_groups"), "groups").getJSONArray("data")))
    }
    private fun snapshot(groupId: String): Pair<PermissionGroup, String> {
        val data = response(JSONObject().put("operation", "get_group_access_snapshot").put("group_id", groupId),
            "group_access_snapshot").getJSONObject("data")
        val group = groups(JSONArray().put(data.getJSONObject("group"))).single()
        val revision = data.getString("revision")
        check(group.id == groupId && revision.isNotEmpty())
        return group to revision
    }
    fun review(access: ManagedFolderAccess, groupId: String, revoke: Boolean): ManagedFolderAccessReview {
        current(access.binding, access.folder)
        val expected = checkNotNull(access.groups.singleOrNull { it.id == groupId })
        val (group, revision) = snapshot(groupId)
        check(group == expected && group.isAdmin(access.binding.account)) { "Group access changed or you are no longer its admin. Refresh and review again." }
        val count = access.count(group)
        check(if (revoke) count > 0 else count < 3) { "This sharing choice is already current." }
        return ManagedFolderAccessReview(access, group, revision, revoke)
    }
    fun apply(review: ManagedFolderAccessReview) {
        // Reads do not publish or repair resources. Provider CAS is the final atomic group/identity guard.
        current(review.access.binding, review.access.folder)
        val (group, revision) = snapshot(review.group.id)
        check(group == review.group && revision == review.revision && group.isAdmin(review.access.binding.account)) {
            "Group access changed after review. Refresh before confirming a new change."
        }
        try {
            response(review.request(), "applied")
        } catch (failure: Exception) {
            throw IllegalStateException("The sharing change was sent, but its outcome could not be confirmed. Refresh folder access before making a new choice; it has not been retried.", failure)
        }
    }
}
