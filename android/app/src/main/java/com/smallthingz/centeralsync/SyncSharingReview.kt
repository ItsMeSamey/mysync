package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

internal data class SyncShareMember(val accountId: String, val role: String)
internal data class SyncShareScope(val appId: String, val resourceId: String)
internal data class SyncSharingReview(
    val id: String,
    val expectedSet: SyncSet,
    val accountGeneration: Long?,
    val providerGeneration: String,
    val groupId: String,
    val groupName: String,
    val groupRevision: String,
    val members: List<SyncShareMember>,
    val existingResources: List<SyncShareScope>,
    val bundle: List<SyncResourceIdentity>,
    val appId: String = CenteralClient.APP_ID,
    val isActiveReview: Boolean = false,
    val isRevocation: Boolean = false,
)

internal class SyncSharingReviewRequired(val groupId: String) : IllegalStateException(
    "This folder is not fully shared with group $groupId. Open Review sharing on this folder, " +
        "review the group's members and resources, then confirm the complete folder grant. " +
        "No files were uploaded or changed by this sharing check.",
)

/** Already-granted bundles do not require group-administrator privileges or a review accessor. */
internal fun requireConfiguredSyncGrants(set: SyncSet, resourceIds: List<String>, groups: List<JSONObject>, appId: String = CenteralClient.APP_ID) {
    check(resourceIds.toSet() == syncResourceKinds(set.id).keys && resourceIds.size == 3)
    for (id in set.groupIds.sorted()) {
        val matches = groups.filter { it.getString("id") == id }
        if (matches.size != 1) throw SyncSharingReviewRequired(id)
        val values = matches.single().getJSONArray("resources")
        val granted = (0 until values.length()).map { index ->
            val entry = values.getJSONObject(index)
            val key = entry.optJSONObject("key") ?: entry
            SyncShareScope(key.getString("app_id"), key.getString("resource_id"))
        }.toSet()
        if (resourceIds.any { SyncShareScope(appId, it) !in granted }) throw SyncSharingReviewRequired(id)
    }
}

internal fun parseSyncSharingReview(set: SyncSet, accountGeneration: Long?, providerGeneration: String,
    groupId: String, response: JSONObject, bundle: List<SyncResourceIdentity>, appId: String = CenteralClient.APP_ID): SyncSharingReview {
    check(set.mode.publishes && groupId in set.groupIds)
    return parseSharingReview(set, accountGeneration, providerGeneration, groupId, response, bundle, appId,
        isActiveReview = false, isRevocation = false)
}

/** Explicit sharing changes current grants without changing the folder's saved scheduler intent. */
internal fun parseActiveSyncSharingReview(set: SyncSet, accountGeneration: Long?, providerGeneration: String,
    groupId: String, response: JSONObject, bundle: List<SyncResourceIdentity>, isRevocation: Boolean,
    appId: String = CenteralClient.APP_ID): SyncSharingReview =
    parseSharingReview(set, accountGeneration, providerGeneration, groupId, response, bundle, appId,
        isActiveReview = true, isRevocation = isRevocation)

private fun parseSharingReview(set: SyncSet, accountGeneration: Long?, providerGeneration: String,
    groupId: String, response: JSONObject, bundle: List<SyncResourceIdentity>, appId: String,
    isActiveReview: Boolean, isRevocation: Boolean): SyncSharingReview {
    check(set.mode.publishes || (isActiveReview && isRevocation))
    check(providerGeneration.isNotBlank()) { "Refresh the Provider before reviewing sharing" }
    check(groupId.isNotBlank())
    requireSharingBundle(set, bundle)
    check(response.getString("result") == "group_access_snapshot") { "Unexpected group access response" }
    val data = response.getJSONObject("data")
    val revision = data.get("revision").let { require(it is String && it.isNotBlank()); it }
    val group = data.getJSONObject("group")
    check(group.getString("id") == groupId) { "The group identity changed" }
    val members = group.getJSONArray("members").let { rows -> (0 until rows.length()).map { index ->
        val member = rows.getJSONObject(index)
        val role = member.getString("role")
        require(role in setOf("admin", "member", "spectator")) { "Unknown group role" }
        SyncShareMember(checkedAccountId(member.getString("public_key")), role)
    } }
    check(members.map { it.accountId }.distinct().size == members.size) { "Ambiguous group membership" }
    check(members.singleOrNull { it.accountId == set.accountId }?.role == "admin") {
        "Sharing this folder requires current group administrator access"
    }
    val scope = group.getJSONArray("resources").let { rows -> (0 until rows.length()).map { index ->
        val resource = rows.getJSONObject(index)
        val key = resource.optJSONObject("key") ?: resource
        SyncShareScope(key.getString("app_id"), key.getString("resource_id"))
    } }
    check(scope.distinct().size == scope.size) { "Ambiguous group resource scope" }
    return SyncSharingReview(UUID.randomUUID().toString(), set, accountGeneration, providerGeneration,
        groupId, group.getString("name"), revision, members, scope, bundle.toList(), appId, isActiveReview, isRevocation)
}

internal fun syncSharingRequest(review: SyncSharingReview): JSONObject {
    check(review.expectedSet.mode.publishes || (review.isActiveReview && review.isRevocation))
    check(review.isActiveReview || review.groupId in review.expectedSet.groupIds)
    check(!review.isRevocation || review.isActiveReview)
    requireSharingBundle(review.expectedSet, review.bundle)
    return JSONObject().put("operation", if (review.isRevocation) "unshare_resources_if_current" else "share_resources_if_current")
        .put("group_id", review.groupId)
        .put("expected_group_revision", review.groupRevision).put("resources", JSONArray().apply {
            review.bundle.forEach { put(JSONObject().put("resource_id", it.id).put("expected_public_key", it.publicKey)) }
        })
}

private fun requireSharingBundle(set: SyncSet, bundle: List<SyncResourceIdentity>) {
    val expected = syncResourceKinds(set.id)
    check(bundle.size == 3 && bundle.map { it.id }.toSet() == expected.keys)
    check(bundle.all { it.kind == expected[it.id] && Regex("[0-9a-fA-F]{64}").matches(it.publicKey) }) {
        "The folder resource identities changed or are incomplete"
    }
}
