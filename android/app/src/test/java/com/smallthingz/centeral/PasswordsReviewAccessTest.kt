package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35], application = android.app.Application::class)
class PasswordsReviewAccessTest {
    private val owner = LocalProviderOwner("a".repeat(64), "b".repeat(64))
    private val principal = LocalPackagePrincipal(PASSWORDS_PACKAGE, 12345, setOf(PASSWORDS_SIGNER_SHA256))
    private val initial = PasswordsReviewMetadata(owner.accountId, "c".repeat(64), "d".repeat(64),
        "reviewed-registration", "e".repeat(32), listOf(PasswordsReviewDevice("f".repeat(64), "Other device", "linux")))
    private class Memory : LocalPermissionPersistence {
        var stored = LocalPermissionState()
        var failReady = false
        override fun load() = LocalPermissionCodec.decode(LocalPermissionCodec.encode(stored))
        override fun save(state: LocalPermissionState) {
            if (failReady && state.entries.any { !it.pending }) throw java.io.IOException("Owned test journal failure")
            stored = LocalPermissionCodec.decode(LocalPermissionCodec.encode(state))
        }
    }
    private inner class Native : LocalPackagePermissionNative {
        var metadata: PasswordsReviewMetadata? = initial
        var current = principal
        var currentProvider = owner
        val applied = mutableListOf<LocalIntegrationGrant>()
        var genericCalls = 0
        override fun currentOwner() = currentProvider
        override fun currentPrincipal(packageName: String) = current
        override fun passwordsReview(owner: LocalProviderOwner, principal: LocalPackagePrincipal) =
            checkNotNull(metadata)
        override fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner, request: String, policy: LocalIntegrationGrant?): String {
            genericCalls++; error("Raw package request was reached")
        }
        override fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long {
            applied += policy
            return policy.revision
        }
        override fun bootstrap(principal: LocalPackagePrincipal, request: String, expectedAccount: String?, expectedProviderGeneration: String?): String {
            genericCalls++; error("Raw package bootstrap was reached")
        }
    }

    @Test fun formerBroadPolicyReadableButNeverRestoredAndStaleReviewCannotConfirm() {
        val store = Memory()
        val native = Native()
        val legacy = LocalIntegrationGrant(principal, owner.accountId, 1, false,
            setOf(LocalIntegrationScope.ResourceRegistration), emptyList())
        // A saved pre-typed policy is readable solely for explicit revoke/review.
        store.save(LocalPermissionState(2, listOf(LocalGrantEntry(legacy, false, "1".repeat(64)))))
        val access = LocalIntegrationAccess(store, native)
        assertNull(access.passwordsPolicy(owner, principal, restore = true))
        assertEquals(legacy, access.snapshot().entries.single().policy)
        assertEquals("passwords_sync", access.snapshot().requests.single().operation)
        assertTrue(native.applied.isEmpty())

        val review = access.review(owner, principal)
        assertEquals(initial, review.passwords)
        native.metadata = initial.copy(devices = initial.devices + PasswordsReviewDevice("1".repeat(64), "Newly linked", "android"))
        val before = access.snapshot()
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync),
            initial.resources, connectionRules = initial.connections) }.isFailure)
        assertEquals(before, access.snapshot())
        assertTrue(native.applied.isEmpty())

        val fresh = access.review(owner, principal)
        val full = checkNotNull(fresh.passwords)
        val result = access.confirm(fresh, setOf(LocalIntegrationScope.PasswordsSync), full.resources,
            connectionRules = full.connections)
        assertTrue(full.matches(result.policy))
        assertEquals(result.policy, access.passwordsPolicy(owner, principal, restore = true))
        assertEquals(1, native.applied.size)
        assertTrue(access.snapshot().requests.isEmpty())
        // Changing resource incarnation is not an update/auto-provision.
        native.metadata = full.copy(resourceKey = "2".repeat(64))
        assertNull(access.passwordsPolicy(owner, principal, restore = true))
        assertEquals(result.policy, access.snapshot().entries.single().policy)
        assertEquals(1, native.applied.size)
    }

    @Test fun absentResourceAndWrongSignerNeverApplyAndRawAliasesDenyBeforeBootstrap() {
        val store = Memory()
        val native = Native()
        val access = LocalIntegrationAccess(store, native)
        native.metadata = null
        assertNull(access.passwordsPolicy(owner, principal, restore = true))
        val review = access.review(owner, principal)
        assertNull(review.passwords)
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync),
            initial.resources, connectionRules = initial.connections) }.isFailure)
        native.current = principal.copy(signerSha256 = setOf("3".repeat(64)))
        assertTrue(runCatching { access.passwordsPolicy(owner, native.current, restore = true) }.isFailure)
        assertTrue(native.applied.isEmpty())
        for (app in listOf(PASSWORDS_PACKAGE, "org.smallthingz.mypass")) {
            val caller = principal.copy(packageName = app)
            for (op in listOf("get_identity","register_app","register_resource","kv_put","kv_delete","list_devices")) {
                val raw = JSONObject().put("operation", op).toString()
                assertTrue(runCatching { access.dispatch(caller, owner, raw) }.isFailure)
                assertTrue(LocalIntegrationPolicy.decide(caller,owner,JSONObject(raw),null,false) is LocalRequestAdmission.Denied)
            }
        }
        assertEquals(0, native.genericCalls)
    }

    @Test fun unsupportedResumeScopeAndPartialRosterDoNotBecomeGrant() {
        val native = Native()
        val access = LocalIntegrationAccess(Memory(), native)
        val review = access.review(owner, principal)
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsLocalResume), emptyList()) }.isFailure)
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync), initial.resources,
            connectionRules = emptyList()) }.isFailure)
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync, LocalIntegrationScope.UseConnections),
            initial.resources, connectionRules = initial.connections) }.isFailure)
        assertTrue(native.applied.isEmpty())
    }
    @Test fun originalNativeAckAndDurableReadyPrecedeSameRevisionAdmission() {
        val store = Memory()
        val native = Native()
        val fence = PasswordsAdmissionFence()
        val events = mutableListOf<String>()
        val access = LocalIntegrationAccess(store, native,
            ownerPolicyChanging = { original, policy ->
                assertEquals(owner, original)
                assertTrue(store.load().entries.single().pending)
                assertTrue(native.applied.isEmpty())
                fence.retire(original, policy.revision)
                assertFalse(fence.allows(original, policy.revision))
                events += "pending"
            }, ownerPolicyAcknowledged = { original, policy ->
                assertEquals(owner, original)
                assertEquals(listOf(policy), native.applied)
                val entry = store.load().entries.single()
                assertFalse(entry.pending)
                assertEquals(policy, entry.policy)
                assertEquals(owner.providerGeneration, entry.appliedProviderGeneration)
                assertFalse(fence.allows(original, policy.revision))
                fence.acknowledged(original, policy.revision)
                events += "ready"
            })
        val review = access.review(owner, principal)
        val applied = access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync),
            initial.resources, connectionRules = initial.connections)
        assertEquals(listOf("pending", "ready"), events)
        assertTrue(fence.allows(owner, applied.policy.revision))
        assertEquals(applied.policy, access.passwordsPolicy(owner, principal, restore = true))
    }

    @Test fun failedReadyJournalNeverAcknowledgesAndExplicitReconcileRestoresSameRevision() {
        val store = Memory().apply { failReady = true }
        val native = Native()
        val fence = PasswordsAdmissionFence()
        val acknowledgments = mutableListOf<Long>()
        val access = LocalIntegrationAccess(store, native,
            ownerPolicyChanging = { original, policy -> fence.retire(original, policy.revision) },
            ownerPolicyAcknowledged = { original, policy ->
                assertFalse(store.load().entries.single().pending)
                fence.acknowledged(original, policy.revision)
                acknowledgments += policy.revision
            })
        val review = access.review(owner, principal)
        assertTrue(runCatching { access.confirm(review, setOf(LocalIntegrationScope.PasswordsSync),
            initial.resources, connectionRules = initial.connections) }.isFailure)
        val pending = store.load().entries.single()
        assertTrue(pending.pending)
        assertEquals(listOf(pending.policy), native.applied)
        assertTrue(acknowledgments.isEmpty())
        assertFalse(fence.allows(owner, pending.policy.revision))
        assertNull(access.passwordsPolicy(owner, principal, restore = true))
        store.failReady = false
        val reconciled = access.reconcile(owner, principal, pending.policy.revision)
        assertFalse(reconciled.pending)
        assertEquals(listOf(pending.policy, pending.policy), native.applied)
        assertEquals(listOf(pending.policy.revision), acknowledgments)
        assertTrue(fence.allows(owner, pending.policy.revision))
        assertEquals(pending.policy, access.passwordsPolicy(owner, principal, restore = true))
    }

    @Test fun restartRestoresKnownRevisionOnlyAfterFreshExactOwnerReady() {
        val store = Memory()
        val native = Native()
        val known = LocalIntegrationGrant(principal, owner.accountId, 3, false,
            setOf(LocalIntegrationScope.PasswordsSync), initial.resources, initial.connections)
        store.save(LocalPermissionState(4, listOf(LocalGrantEntry(known, false, owner.providerGeneration))))
        val replacement = owner.copy(providerGeneration = "9".repeat(64))
        native.currentProvider = replacement
        val fence = PasswordsAdmissionFence()
        val access = LocalIntegrationAccess(store, native,
            ownerPolicyChanging = { original, policy ->
                assertEquals(replacement, original)
                assertTrue(store.load().entries.single().pending)
                fence.retire(original, policy.revision)
                assertFalse(fence.allows(original, policy.revision))
            }, ownerPolicyAcknowledged = { original, policy ->
                assertEquals(replacement, original)
                assertEquals(replacement.providerGeneration, store.load().entries.single().appliedProviderGeneration)
                assertFalse(fence.allows(original, policy.revision))
                fence.acknowledged(original, policy.revision)
            })
        assertNull(access.passwordsPolicy(replacement, principal, restore = false))
        assertEquals(known, access.passwordsPolicy(replacement, principal, restore = true))
        assertEquals(listOf(known), native.applied)
        assertTrue(fence.allows(replacement, known.revision))
        fence.retire(owner, known.revision + 1)
        assertTrue(fence.allows(replacement, known.revision))
    }

}
