package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35])
class LocalIntegrationSharingTest {
    private val principal = LocalPackagePrincipal("org.example.browser", 20001, setOf("a".repeat(64)))
    private val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
    private val identity = LocalSharingResource("settings", "d".repeat(64))
    private fun approval() = LocalSharingApproval("group-1", "opaque-reviewed-revision", LocalSharingAction.Share, listOf(identity))
    private fun grant(version: Int = 3, approvals: List<LocalSharingApproval> = listOf(approval())) =
        LocalIntegrationGrant(principal, owner.accountId, 1, false, emptySet(), emptyList(), schemaVersion = version, sharingApprovals = approvals)
    private fun state(policy: LocalIntegrationGrant) = LocalPermissionState(2, listOf(LocalGrantEntry(policy, false, owner.providerGeneration)))
    private fun request(value: LocalSharingApproval = approval()): JSONObject = JSONObject()
        .put("operation", if (value.action == LocalSharingAction.Share) "share_resources_if_current" else "unshare_resources_if_current")
        .put("group_id", value.groupId).put("expected_group_revision", value.expectedGroupRevision)
        .put("resources", JSONArray(value.resources.map { it.json() }))
    private fun admitted(policy: LocalIntegrationGrant, request: JSONObject): Boolean =
        LocalIntegrationPolicy.decide(principal, owner, request, policy, false) is LocalRequestAdmission.Scoped
    private fun resource(id: String = identity.resourceId, key: String = identity.expectedPublicKey, kind: String = "key_value", metadata: JSONObject = JSONObject()): JSONObject =
        JSONObject().put("key", JSONObject().put("app_id", principal.packageName).put("resource_id", id))
            .put("display_name", "Browser settings").put("kind", kind).put("public_key", key).put("metadata", metadata)
    private fun snapshot() = JSONObject().put("local_public_key", owner.accountId).put("resources", JSONArray().put(resource()))
        .put("groups", JSONArray().put(group()))
    private fun group(): JSONObject = JSONObject().put("id", "group-1").put("name", "Settings collaborators")
        .put("members", JSONArray().put(JSONObject().put("public_key", owner.accountId).put("role", "admin"))
            .put(JSONObject().put("public_key", "e".repeat(64)).put("role", "member")))
        .put("resources", JSONArray())
    private fun response(revision: String = approval().expectedGroupRevision, group: JSONObject = group()) = JSONObject()
        .put("result", "group_access_snapshot").put("provider_generation", owner.providerGeneration)
        .put("data", JSONObject().put("revision", revision).put("group", group))
    private fun prepared(permission: LocalPermissionReview = LocalPermissionReview(owner, principal, 0)): LocalSharingReview =
        localPrepareSharingReview(permission, snapshot(), localSharingChoices(snapshot(), principal.packageName).single(),
            "group-1", response(), LocalSharingAction.Share)

    @Test fun legacySchemasNeverGainSharingApprovalAndRejectNonemptyInjectedField() {
        for (version in listOf(1, 2)) {
            val old = grant(version, emptyList())
            val encoded = LocalPermissionCodec.encode(state(old))
            assertEquals(old, LocalPermissionCodec.decode(encoded).entries.single().policy)
            val json = JSONObject(encoded)
            val policy = json.getJSONArray("entries").getJSONObject(0).getJSONObject("policy")
            policy.put("sharing_approvals", JSONArray())
            assertTrue(LocalPermissionCodec.decode(json.toString()).entries.single().policy.sharingApprovals.isEmpty())
            policy.put("sharing_approvals", JSONArray().put(approval().json()))
            assertTrue(runCatching { LocalPermissionCodec.decode(json.toString()) }.isFailure)
        }
    }

    @Test fun schemaThreeRoundTripPreservesReviewedOrderWhileMatchingIsOrderIndependent() {
        val second = LocalSharingResource("other-setting", "f".repeat(64))
        val exact = approval().copy(resources = listOf(second, identity))
        val policy = grant(approvals = listOf(exact))
        assertEquals(policy, LocalPermissionCodec.decode(LocalPermissionCodec.encode(state(policy))).entries.single().policy)
        assertTrue(admitted(policy, request(exact.copy(resources = listOf(identity, second)))))
        assertTrue(runCatching { grant(approvals = listOf(exact, exact.copy(resources = exact.resources.reversed()))) }.isFailure)
    }

    @Test fun exactApprovalGrantsOnlyConditionalBundleAndScopedGroupRead() {
        val policy = grant()
        assertTrue(admitted(policy, request()))
        assertTrue(admitted(policy, JSONObject().put("operation", "get_group_access_snapshot").put("group_id", "group-1")))
        for (operation in listOf("kv_get", "kv_put", "register_resource", "list_groups", "add_group_member", "set_group_role", "share_resource_if_current")) {
            assertFalse(operation, admitted(policy, JSONObject().put("operation", operation).put("resource_id", identity.resourceId)
                .put("expected_public_key", identity.expectedPublicKey).put("group_id", "group-1")))
        }
        assertTrue(policy.resources.isEmpty())
        assertTrue(policy.scopes.isEmpty())
    }

    @Test fun changedActionGroupRevisionOrWholeBundleIsDenied() {
        val extra = LocalSharingResource("second", "f".repeat(64))
        val expected = approval().copy(resources = listOf(identity, extra))
        val policy = grant(approvals = listOf(expected))
        for (changed in listOf(expected.copy(action = LocalSharingAction.Unshare), expected.copy(groupId = "other"),
            expected.copy(expectedGroupRevision = "later"), expected.copy(resources = listOf(identity)),
            expected.copy(resources = listOf(identity.copy(expectedPublicKey = "9".repeat(64)), extra)),
            expected.copy(resources = expected.resources + LocalSharingResource("third", "8".repeat(64))))) {
            assertFalse(admitted(policy, request(changed)))
        }
        assertFalse(admitted(policy, JSONObject().put("operation", "get_group_access_snapshot").put("group_id", "other")))
    }

    @Test fun malformedDuplicateAndOversizedApprovalInputsAreRejected() {
        assertTrue(runCatching { approval().copy(resources = listOf(identity, identity)) }.isFailure)
        assertTrue(runCatching { approval().copy(expectedGroupRevision = "x".repeat(257)) }.isFailure)
        assertTrue(runCatching { approval().copy(resources = emptyList()) }.isFailure)
        val malformed = approval().json().put("unexpected", true)
        assertTrue(runCatching { LocalSharingApproval.parse(malformed) }.isFailure)
        val tooMany = (0..4096).map { approval().copy(groupId = "group-$it") }
        assertTrue(runCatching { grant(approvals = tooMany) }.isFailure)
    }

    @Test fun preparedReviewRejectsOtherGroupProviderAccountAndReplacementResource() {
        val permission = LocalPermissionReview(owner, principal, 0)
        val source = snapshot()
        val selected = localSharingChoices(source, principal.packageName).single()
        assertTrue(runCatching { localPrepareSharingReview(permission, source, selected, "another", response(), LocalSharingAction.Share) }.isFailure)
        assertTrue(runCatching { localPrepareSharingReview(permission, source, selected, "group-1",
            response().put("provider_generation", "9".repeat(64)), LocalSharingAction.Share) }.isFailure)
        assertTrue(runCatching { localPrepareSharingReview(permission, source.put("local_public_key", "8".repeat(64)), selected,
            "group-1", response(), LocalSharingAction.Share) }.isFailure)
        val replacement = snapshot().put("resources", JSONArray().put(resource(key = "7".repeat(64))))
        assertTrue(runCatching { localPrepareSharingReview(permission, replacement, selected, "group-1", response(), LocalSharingAction.Share) }.isFailure)
    }

    @Test fun groupRevisionActionAndMembershipChangesRequireNewExplicitReview() {
        val reviewed = prepared()
        reviewed.requireSameReview(prepared())
        assertTrue(runCatching { reviewed.requireSameReview(reviewed.copy(approval = reviewed.approval.copy(expectedGroupRevision = "new"))) }.isFailure)
        assertTrue(runCatching { reviewed.requireSameReview(reviewed.copy(approval = reviewed.approval.copy(action = LocalSharingAction.Unshare))) }.isFailure)
        assertTrue(runCatching { reviewed.requireSameReview(reviewed.copy(group = reviewed.group.copy(members = reviewed.group.members.take(1)))) }.isFailure)
        assertTrue(runCatching { localAppendSharingApproval(null, reviewed.copy(permission = reviewed.permission.copy(expectedRevision = 1))) }.isFailure)
    }

    @Test fun partialFolderBundleIsUnavailableInsteadOfFallingBackToIndividualResource() {
        val set = "1".repeat(32)
        fun component(part: String, kind: String) = resource("sync/$set/$part", kind = kind,
            metadata = JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Folder"))
        val source = snapshot().put("resources", JSONArray().put(component("files", "hyperdrive")).put(component("manifest", "key_value")))
        assertTrue(localSharingChoices(source, principal.packageName).isEmpty())
        source.getJSONArray("resources").put(component("entries", "append_only_log"))
        assertEquals(3, localSharingChoices(source, principal.packageName).single().resources.size)
    }

    private class Memory : LocalPermissionPersistence {
        var value = LocalPermissionState()
        override fun load() = LocalPermissionCodec.decode(LocalPermissionCodec.encode(value))
        override fun save(state: LocalPermissionState) { value = LocalPermissionCodec.decode(LocalPermissionCodec.encode(state)) }
    }
    private inner class Native : LocalPackagePermissionNative {
        var ownerNow = owner
        var principalNow = principal
        var loseReply = false
        val applied = mutableListOf<LocalIntegrationGrant>()
        var requests = 0
        override fun currentOwner() = ownerNow
        override fun currentPrincipal(packageName: String) = principalNow
        override fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner, request: String, policy: LocalIntegrationGrant?): String {
            requests++; return "native-response"
        }
        override fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long {
            applied += policy
            if (loseReply) error("unconfirmed native apply")
            return policy.revision
        }
        override fun bootstrap(principal: LocalPackagePrincipal, request: String, expectedAccount: String?, expectedProviderGeneration: String?) = "bootstrap"
    }

    @Test fun savingApprovalDoesNotExecuteShareOrGrantContentAndStaleConfirmCannotReplaceIt() {
        val memory = Memory(); val native = Native(); val access = LocalIntegrationAccess(memory, native)
        val review = access.review(owner, principal)
        val result = access.confirm(review, emptySet(), emptyList(), sharingApprovals = listOf(approval()))
        assertEquals(listOf(approval()), result.policy.sharingApprovals)
        assertEquals(0, native.requests)
        assertTrue(result.policy.resources.isEmpty()); assertTrue(result.policy.scopes.isEmpty())
        assertTrue(runCatching { access.confirm(review, emptySet(), emptyList(), sharingApprovals = listOf(approval().copy(expectedGroupRevision = "new"))) }.isFailure)
        assertEquals(1, native.applied.size)
        native.principalNow = principal.copy(uid = principal.uid + 1)
        assertTrue(runCatching { access.review(owner, principal) }.isFailure)
    }

    @Test fun unknownApplyRetainsExactApprovalAndOnlyExplicitReconcileReusesIt() {
        val memory = Memory(); val native = Native(); val access = LocalIntegrationAccess(memory, native)
        native.loseReply = true
        assertTrue(runCatching { access.confirm(access.review(owner, principal), emptySet(), emptyList(), sharingApprovals = listOf(approval())) }.isFailure)
        val pending = memory.load().entries.single()
        assertTrue(pending.pending)
        assertTrue(runCatching { access.dispatch(principal, owner, request().toString()) }.isFailure)
        assertEquals(0, native.requests)
        native.loseReply = false
        val result = access.reconcile(owner, principal, pending.policy.revision)
        assertEquals(native.applied[0], native.applied[1])
        assertEquals(pending.policy.sharingApprovals, result.policy.sharingApprovals)
        assertFalse(result.pending)
    }

    @Test fun revokeClearsApprovalsAndRestoreDoesNotRenewAnOldGroupRevision() {
        val memory = Memory(); val native = Native(); val access = LocalIntegrationAccess(memory, native)
        access.confirm(access.review(owner, principal), emptySet(), emptyList(), sharingApprovals = listOf(approval()))
        native.ownerNow = owner.copy(providerGeneration = "7".repeat(64))
        access.restoreReviewedPolicy(native.ownerNow, principal)
        assertEquals(native.applied[0], native.applied[1])
        assertEquals(approval().expectedGroupRevision, memory.load().entries.single().policy.sharingApprovals.single().expectedGroupRevision)
        val revoked = access.confirm(access.review(native.ownerNow, principal), emptySet(), emptyList(), revoke = true,
            sharingApprovals = listOf(approval()))
        assertTrue(revoked.policy.revoked); assertTrue(revoked.policy.sharingApprovals.isEmpty())
        assertFalse(admitted(revoked.policy, request()))
    }

    @Test fun narrowApprovalDoesNotRemoveExistingBroadRightsOrOtherExactApprovals() {
        val oldApproval = approval().copy(groupId = "another", expectedGroupRevision = "old")
        val old = grant(approvals = listOf(oldApproval)).copy(scopes = setOf(LocalIntegrationScope.GroupAdmin),
            resources = listOf(LocalResourceGrant(identity.resourceId, identity.expectedPublicKey, false, false, true)))
        val additions = localAppendSharingApproval(old, prepared(LocalPermissionReview(owner, principal, old.revision)))
        val memory = Memory().also { it.value = state(old) }; val native = Native(); val access = LocalIntegrationAccess(memory, native)
        val current = access.confirm(access.review(owner, principal), old.scopes, old.resources, sharingApprovals = additions)
        assertEquals(old.scopes, current.policy.scopes); assertEquals(old.resources, current.policy.resources)
        assertTrue(oldApproval in current.policy.sharingApprovals); assertTrue(approval() in current.policy.sharingApprovals)
    }

    @Test fun dashboardConfirmationReadsWithinOriginalOwnerThenPersistsExactPolicy() {
        val accountOwner = AccountOperationOwner(bootstrap = { owner.accountId }, signedOut = "signed-out", dispatch = { it() })
        val ready = CountDownLatch(1); val finished = CountDownLatch(1); val sawBusy = AtomicBoolean(false)
        val memory = Memory(); val native = Native(); val access = LocalIntegrationAccess(memory, native)
        val reads = java.util.Collections.synchronizedList(mutableListOf<DashboardRequest?>())
        val binding = accountOwner.subscribe { state ->
            if (state.identity == owner.accountId && state.operation == null) ready.countDown()
            if (state.dashboard.operation == DashboardRequest.Mutation) sawBusy.set(true)
            if (sawBusy.get() && state.dashboard.operation == null) finished.countDown()
        }
        try {
            assertTrue(ready.await(3, TimeUnit.SECONDS))
            val token = Any()
            val generation = accountOwner.snapshot().accountGeneration
            accountOwner.attachDashboardUi(token, owner.accountId, generation)
            val permission = access.review(owner, principal)
            val choice = localSharingChoices(snapshot(), principal.packageName).single()
            val reader = LocalSharingReader(native::currentOwner, native::currentPrincipal, ::snapshot) { selected, groupId ->
                assertEquals(permission, selected); assertEquals("group-1", groupId)
                reads += accountOwner.snapshot().dashboard.operation
                response()
            }
            // Standalone read acquires normal account admission, as BuiltinProviderRequests.desktop does.
            val reviewed = accountOwner.executeBuiltin({ it.identity == owner.accountId && it.accountGeneration == generation }) {
                reader.readOwned(permission, choice, "group-1", LocalSharingAction.Share)
            }
            assertTrue(accountOwner.submitDashboard(owner.accountId, token, DashboardRequest.Mutation) {
                val nested = runCatching { accountOwner.executeBuiltin({ true }) { error("Nested admission must not execute") } }
                check(nested.exceptionOrNull()?.message?.contains("cannot block the account worker") == true)
                // Actual confirmation uses the already-owned read body, never executeBuiltin again.
                reviewed.requireSameReview(reader.readOwned(permission, choice, "group-1", LocalSharingAction.Share))
                access.confirm(permission, emptySet(), emptyList(), sharingApprovals = localAppendSharingApproval(null, reviewed))
                null
            })
            assertTrue(finished.await(3, TimeUnit.SECONDS))
            assertNull(accountOwner.snapshot().dashboard.error)
            assertEquals(listOf(null, DashboardRequest.Mutation), reads.toList())
            assertEquals(1, native.applied.size)
            assertEquals(listOf(approval()), memory.load().entries.single().policy.sharingApprovals)
            assertEquals(0, native.requests)
        } finally {
            binding.close()
            accountOwner.close()
        }
    }
}
