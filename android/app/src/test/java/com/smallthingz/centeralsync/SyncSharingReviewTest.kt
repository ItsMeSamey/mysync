package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncSharingReviewTest {
    private val account = "a".repeat(64)
    private val set = SyncSet("b".repeat(32), "Folder", "content://documents/tree/root", setOf("group"), accountId = account)
    private val bundle = syncResourceKinds(set.id).map { (id, kind) ->
        SyncResourceIdentity(id, sha256(id.toByteArray()), kind)
    }
    private fun snapshot() = JSONObject().put("result", "group_access_snapshot").put("data", JSONObject()
        .put("revision", "opaque-reviewed-revision")
        .put("group", JSONObject().put("id", "group").put("name", "Shared folder")
            .put("members", JSONArray()
                .put(JSONObject().put("public_key", account).put("role", "admin"))
                .put(JSONObject().put("public_key", "c".repeat(64)).put("role", "spectator")))
            .put("resources", JSONArray().put(JSONObject().put("app_id", "other.app").put("resource_id", "existing")))))

    @Test fun reviewRetainsCompleteScopeAndWireBindsAllThreeIdentitiesToOriginalRevision() {
        val response = snapshot()
        val review = parseSyncSharingReview(set, 11L, "provider-v1", "group", response, bundle)
        response.getJSONObject("data").put("revision", "later-revision")
        response.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(1).put("role", "admin")
        assertEquals("spectator", review.members[1].role)
        assertEquals(listOf(SyncShareScope("other.app", "existing")), review.existingResources)
        assertEquals(11L, review.accountGeneration)
        assertEquals("provider-v1", review.providerGeneration)
        val request = syncSharingRequest(review)
        assertEquals("share_resources_if_current", request.getString("operation"))
        assertEquals("opaque-reviewed-revision", request.getString("expected_group_revision"))
        val resources = request.getJSONArray("resources")
        assertEquals(3, resources.length())
        for (index in bundle.indices) {
            assertEquals(bundle[index].id, resources.getJSONObject(index).getString("resource_id"))
            assertEquals(bundle[index].publicKey, resources.getJSONObject(index).getString("expected_public_key"))
        }
    }

    @Test fun malformedOrDifferentScopeCannotBecomeReview() {
        for (malform in listOf<(JSONObject) -> Unit>(
            { it.getJSONObject("data").put("revision", "") },
            { it.getJSONObject("data").getJSONObject("group").put("id", "other") },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(0).put("role", "member") },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(1).put("public_key", account) },
            { val rows = it.getJSONObject("data").getJSONObject("group").getJSONArray("resources"); rows.put(rows.getJSONObject(0)) },
        )) {
            val response = snapshot().also(malform)
            assertThrows(RuntimeException::class.java) {
                parseSyncSharingReview(set, 11L, "provider-v1", "group", response, bundle)
            }
        }
        assertThrows(IllegalStateException::class.java) {
            parseSyncSharingReview(set, 11L, "provider-v1", "group", snapshot(), bundle.take(2))
        }
    }

    @Test fun pregrantedFolderDoesNotNeedAdminSnapshotAndIncompleteBundlePauses() {
        val group = snapshot().getJSONObject("data").getJSONObject("group")
        group.getJSONArray("members").getJSONObject(0).put("role", "member")
        group.put("resources", JSONArray().apply { bundle.forEach {
            put(JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", it.id))
        } })
        requireConfiguredSyncGrants(set, bundle.map { it.id }, listOf(group))
        group.getJSONArray("resources").remove(2)
        assertThrows(SyncSharingReviewRequired::class.java) {
            requireConfiguredSyncGrants(set, bundle.map { it.id }, listOf(group))
        }
    }

    @Test fun activeGrantAndRevokeAcceptUnconfiguredFolderWithoutChangingSavedGroups() {
        val unconfigured = set.copy(groupIds = emptySet())
        for (revoke in listOf(false, true)) {
            val response = snapshot()
            val review = parseActiveSyncSharingReview(unconfigured, 11L, "provider-v1", "group", response, bundle, revoke)
            assertTrue(review.isActiveReview)
            assertEquals(revoke, review.isRevocation)
            assertEquals(unconfigured, review.expectedSet)
            assertTrue(review.expectedSet.groupIds.isEmpty())
            response.getJSONObject("data").put("revision", "replacement-group-revision")
            val request = syncSharingRequest(review)
            assertEquals(if (revoke) "unshare_resources_if_current" else "share_resources_if_current", request.getString("operation"))
            assertEquals("group", request.getString("group_id"))
            assertEquals("opaque-reviewed-revision", request.getString("expected_group_revision"))
            assertEquals(setOf("operation", "group_id", "expected_group_revision", "resources"), request.keys().asSequence().toSet())
            val resources = request.getJSONArray("resources")
            assertEquals(3, resources.length())
            bundle.forEachIndexed { index, identity ->
                val resource = resources.getJSONObject(index)
                assertEquals(setOf("resource_id", "expected_public_key"), resource.keys().asSequence().toSet())
                assertEquals(identity.id, resource.getString("resource_id"))
                assertEquals(identity.publicKey, resource.getString("expected_public_key"))
            }
        }
        assertTrue(unconfigured.groupIds.isEmpty())
        assertEquals(setOf("group"), set.groupIds)
    }

    @Test fun legacyReviewStillRejectsUnconfiguredGroupAndCannotProduceRevocation() {
        assertThrows(IllegalStateException::class.java) {
            parseSyncSharingReview(set.copy(groupIds = emptySet()), 11L, "provider-v1", "group", snapshot(), bundle)
        }
        val legacy = parseSyncSharingReview(set, 11L, "provider-v1", "group", snapshot(), bundle)
        assertFalse(legacy.isActiveReview)
        assertFalse(legacy.isRevocation)
        assertThrows(IllegalStateException::class.java) { syncSharingRequest(legacy.copy(isRevocation = true)) }
        assertThrows(IllegalStateException::class.java) {
            syncSharingRequest(legacy.copy(expectedSet = set.copy(groupIds = emptySet())))
        }
    }

    @Test fun activeReviewRetainsAuthoritativePartialAndCompleteScopeWithoutInferringSavedIntent() {
        for (count in 0..3) {
            val response = snapshot()
            response.getJSONObject("data").getJSONObject("group").put("resources", JSONArray().apply {
                bundle.take(count).forEach { put(JSONObject().put("key", JSONObject()
                    .put("app_id", CenteralClient.APP_ID).put("resource_id", it.id))) }
                put(JSONObject().put("app_id", "foreign.app").put("resource_id", bundle.last().id))
            })
            val review = parseActiveSyncSharingReview(set.copy(groupIds = emptySet()), 11L, "provider-v1", "group", response, bundle, false)
            assertEquals(count, review.existingResources.count { it.appId == CenteralClient.APP_ID })
            assertEquals(count + 1, review.existingResources.size)
            assertTrue(review.expectedSet.groupIds.isEmpty())
        }
    }

    @Test fun activeReviewRejectsForeignOrReplacedGroupAndLostAdministratorAccess() {
        for (revoke in listOf(false, true)) for (malform in listOf<(JSONObject) -> Unit>(
            { it.getJSONObject("data").getJSONObject("group").put("id", "replacement-group") },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(0).put("public_key", "d".repeat(64)) },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(0).put("role", "member") },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(1).put("public_key", account) },
            { it.getJSONObject("data").put("revision", "") },
        )) {
            assertThrows(RuntimeException::class.java) {
                parseActiveSyncSharingReview(set.copy(groupIds = emptySet()), 11L, "provider-v1", "group", snapshot().also(malform), bundle, revoke)
            }
        }
    }

    @Test fun receiveOnlyActiveRevokeRetainsExactConditionalBundleWithoutEnablingSending() {
        val receiving = set.copy(mode = SyncMode.ReceiveOnly, groupIds = emptySet())
        val review = parseActiveSyncSharingReview(receiving, 11L, "provider-v1", "group", snapshot(), bundle, true)
        val request = syncSharingRequest(review)
        assertEquals(receiving, review.expectedSet)
        assertFalse(review.expectedSet.mode.publishes)
        assertTrue(review.expectedSet.groupIds.isEmpty())
        assertTrue(review.isActiveReview && review.isRevocation)
        assertEquals("unshare_resources_if_current", request.getString("operation"))
        assertEquals("group", request.getString("group_id"))
        assertEquals("opaque-reviewed-revision", request.getString("expected_group_revision"))
        val resources = request.getJSONArray("resources")
        assertEquals(3, resources.length())
        bundle.forEachIndexed { index, identity ->
            assertEquals(identity.id, resources.getJSONObject(index).getString("resource_id"))
            assertEquals(identity.publicKey, resources.getJSONObject(index).getString("expected_public_key"))
        }
        assertThrows(IllegalStateException::class.java) { syncSharingRequest(review.copy(isRevocation = false)) }
        assertThrows(IllegalStateException::class.java) { syncSharingRequest(review.copy(isActiveReview = false)) }
    }

    @Test fun receiveOnlyStillRejectsActiveGrantAndLegacyConfiguredGrant() {
        val receiving = set.copy(mode = SyncMode.ReceiveOnly)
        assertThrows(IllegalStateException::class.java) {
            parseActiveSyncSharingReview(receiving, 11L, "provider-v1", "group", snapshot(), bundle, false)
        }
        assertThrows(IllegalStateException::class.java) {
            parseSyncSharingReview(receiving, 11L, "provider-v1", "group", snapshot(), bundle)
        }
        val legacy = parseSyncSharingReview(set, 11L, "provider-v1", "group", snapshot(), bundle)
        assertThrows(IllegalStateException::class.java) { syncSharingRequest(legacy.copy(expectedSet = receiving)) }
    }

    @Test fun receiveOnlyRevokeStillRequiresExactGroupAdminAndCompleteBundle() {
        val receiving = set.copy(mode = SyncMode.ReceiveOnly, groupIds = emptySet())
        for (malform in listOf<(JSONObject) -> Unit>(
            { it.getJSONObject("data").getJSONObject("group").put("id", "replacement-group") },
            { it.getJSONObject("data").getJSONObject("group").getJSONArray("members").getJSONObject(0).put("role", "member") },
            { it.getJSONObject("data").put("revision", "") },
        )) assertThrows(RuntimeException::class.java) {
            parseActiveSyncSharingReview(receiving, 11L, "provider-v1", "group", snapshot().also(malform), bundle, true)
        }
        assertThrows(IllegalStateException::class.java) {
            parseActiveSyncSharingReview(receiving, 11L, "provider-v1", "group", snapshot(), bundle.take(2), true)
        }
    }

    @Test fun activeReviewAndWireRejectIncompleteForeignOrMalformedResourceIdentities() {
        val review = parseActiveSyncSharingReview(set.copy(groupIds = emptySet()), 11L, "provider-v1", "group", snapshot(), bundle, true)
        for (invalid in listOf(
            bundle.take(2),
            listOf(bundle[0], bundle[0], bundle[2]),
            listOf(bundle[0].copy(id = "sync/another-folder/files")) + bundle.drop(1),
            listOf(bundle[0].copy(kind = "key_value")) + bundle.drop(1),
            listOf(bundle[0].copy(publicKey = "unknown")) + bundle.drop(1),
        )) {
            assertThrows(IllegalStateException::class.java) {
                parseActiveSyncSharingReview(set.copy(groupIds = emptySet()), 11L, "provider-v1", "group", snapshot(), invalid, false)
            }
            assertThrows(IllegalStateException::class.java) { syncSharingRequest(review.copy(bundle = invalid)) }
        }
    }
}
