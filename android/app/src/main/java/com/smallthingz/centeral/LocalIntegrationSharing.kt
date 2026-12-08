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

internal data class LocalSharingReview(
    val permission: LocalPermissionReview,
    val approval: LocalSharingApproval,
    val group: PermissionGroup,
    val bundleLabel: String,
) {
    /** A client preflight only. The external operation still checks the live token atomically. */
    fun requireSameReview(fresh: LocalSharingReview) {
        check(permission == fresh.permission && approval.normalized() == fresh.approval.normalized() && group == fresh.group) {
            "The account, group or resource bundle changed. Review this sharing action again."
        }
    }
}

/** Called inside executeBuiltin's read owner or Main's already admitted dashboard worker. */
internal class LocalSharingReader(
    private val currentOwner: () -> LocalProviderOwner?,
    private val currentPrincipal: (String) -> LocalPackagePrincipal,
    private val snapshot: () -> JSONObject,
    private val requestGroup: (LocalPermissionReview, String) -> JSONObject,
) {
    fun readOwned(permission: LocalPermissionReview, choice: LocalResourceChoice, groupId: String,
        action: LocalSharingAction): LocalSharingReview {
        fun checkOwner() {
            check(currentOwner() == permission.owner && currentPrincipal(permission.principal.packageName) == permission.principal) {
                "The account, Provider or installed app changed. Open a new review."
            }
        }
        checkOwner()
        val response = requestGroup(permission, groupId)
        if (response.optString("result") == "error") {
            throw IllegalStateException(sharingReadFailureMessage(response.optJSONObject("data")?.opt("message")))
        }
        val fresh = snapshot()
        checkOwner()
        return localPrepareSharingReview(permission, fresh, choice, groupId, response, action)
    }
}

internal fun localSharingGroups(snapshot: JSONObject, account: String): List<PermissionGroup> {
    check(snapshot.getString("local_public_key") == account) { "The account changed." }
    val groups = snapshot.getJSONArray("groups")
    val ids = (0 until groups.length()).map { groups.getJSONObject(it).getString("id") }
    check(ids.distinct().size == ids.size) { "The group snapshot contains duplicate identities." }
    return ids.map { id -> checkNotNull(snapshot.permissionGroup(id)) { "A group's access scope could not be read." } }
        .filter { it.isAdmin(account) }
}

internal fun localSharingChoices(snapshot: JSONObject, packageName: String): List<LocalResourceChoice> =
    localResourceChoices(snapshot, packageName).filter { choice ->
        val folder = Regex("sync/([0-9a-f]{32})/(files|manifest|entries)")
        val components = choice.resources.mapNotNull { folder.matchEntire(it.resourceId) }
        components.isEmpty() || (components.size == 3 && choice.resources.size == 3 &&
            components.map { it.groupValues[1] }.distinct().size == 1 &&
            components.map { it.groupValues[2] }.toSet() == setOf("files", "manifest", "entries"))
    }

internal fun localPrepareSharingReview(
    permission: LocalPermissionReview,
    snapshot: JSONObject,
    choice: LocalResourceChoice,
    selectedGroupId: String,
    groupResponse: JSONObject,
    action: LocalSharingAction,
): LocalSharingReview {
    check(snapshot.getString("local_public_key") == permission.owner.accountId) { "The account changed." }
    check(choice in localSharingChoices(snapshot, permission.principal.packageName)) {
        "The selected resource bundle changed. Refresh the review."
    }
    check(groupResponse.getString("result") == "group_access_snapshot") { "The group review was not returned." }
    check(groupResponse.opt("provider_generation") == permission.owner.providerGeneration) { "The Provider changed during group review." }
    val data = groupResponse.getJSONObject("data")
    val rawGroup = data.getJSONObject("group")
    val groupId = rawGroup.getString("id")
    check(groupId == selectedGroupId) { "The Provider returned a different group." }
    val group = checkNotNull(JSONObject().put("groups", JSONArray().put(rawGroup)).permissionGroup(groupId)) {
        "The complete group membership and resource scope could not be read."
    }
    check(group.isAdmin(permission.owner.accountId)) { "Only a current group admin can approve this sharing change." }
    val resources = choice.resources.map { LocalSharingResource(it.resourceId, it.expectedPublicKey) }
    val approval = LocalSharingApproval(groupId, data.get("revision") as String, action, resources)
    val current = resources.count { resource -> PermissionResourceKey(permission.principal.packageName, resource.resourceId) in group.resources }
    check(if (action == LocalSharingAction.Share) current < resources.size else current > 0) {
        "This group's sharing state already matches the selected action. No approval is needed."
    }
    return LocalSharingReview(permission, approval, group, choice.label)
}

/** Keeps other saved grants intact. Re-approving a changed group always needs a newly displayed review. */
internal fun localAppendSharingApproval(
    saved: LocalIntegrationGrant?, review: LocalSharingReview,
): List<LocalSharingApproval> {
    if (saved == null) check(review.permission.expectedRevision == 0L) { "The saved app permission is unavailable." }
    if (saved != null) check(saved.principal == review.permission.principal && saved.accountId == review.permission.owner.accountId &&
        saved.revision == review.permission.expectedRevision) { "The saved app permission changed. Open a new review." }
    val previous = saved?.takeUnless { it.revoked }?.sharingApprovals.orEmpty()
    return if (previous.any { it.normalized() == review.approval.normalized() }) previous else previous + review.approval
}
