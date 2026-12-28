package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35])
class LocalIntegrationAccessTest {
    private val principal = LocalPackagePrincipal("org.example.browser", 20001, setOf("a".repeat(64)))
    private val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
    private fun read(id: String = "settings") = LocalResourceGrant(id, "d".repeat(64), read = true, write = false, share = false)
    private fun request(operation: String, id: String? = null) = JSONObject().put("operation", operation).apply { if (id != null) put("resource_id", id) }.toString()

    private class Memory : LocalPermissionPersistence {
        var state = LocalPermissionState()
        var failSave = false
        var loadFailure: Exception? = null
        override fun load(): LocalPermissionState {
            loadFailure?.let { throw it }
            return LocalPermissionCodec.decode(LocalPermissionCodec.encode(state))
        }
        override fun save(state: LocalPermissionState) {
            if (failSave) error("disk full")
            this.state = LocalPermissionCodec.decode(LocalPermissionCodec.encode(state))
        }
    }
    private inner class Native : LocalPackagePermissionNative {
        var ownerNow: LocalProviderOwner? = owner
        var principalNow = principal
        var packageUnavailable = false
        val applies = java.util.Collections.synchronizedList(mutableListOf<LocalIntegrationGrant>())
        var requests = 0
        var lastRequestPolicy: LocalIntegrationGrant? = null
        var loseApplyReply = false
        var afterApply: (() -> Unit)? = null
        var beforeApplyReceipt: ((LocalIntegrationGrant) -> Unit)? = null
        override fun currentOwner() = ownerNow
        override fun currentPrincipal(packageName: String): LocalPackagePrincipal {
            if (packageUnavailable) throw LocalPackageVerificationException(LocalPackageVerificationIssue.AppUnavailable)
            return principalNow
        }
        override fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner, request: String, policy: LocalIntegrationGrant?): String {
            requests++
            lastRequestPolicy = policy
            return "native-owned-dispatch"
        }
        override fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long {
            applies += policy
            beforeApplyReceipt?.invoke(policy)
            afterApply?.invoke()
            if (loseApplyReply) error("native reply lost")
            return policy.revision
        }
        override fun bootstrap(principal: LocalPackagePrincipal, request: String, expectedAccount: String?, expectedProviderGeneration: String?): String {
            check(expectedAccount == null || ownerNow?.accountId == expectedAccount)
            check(expectedProviderGeneration == null || ownerNow?.providerGeneration == expectedProviderGeneration)
            return "identity-only"
        }
    }

    @Test fun accountPrivateStorageUsesTheGrantedProviderPermissionWithoutAnotherReview() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val resource = "account-only-v1:credentials"
        val requests = listOf(
            JSONObject().put("operation", "register_app").put("display_name", "Mail").put("protocols", org.json.JSONArray()),
            JSONObject().put("operation", "register_resource").put("id", resource).put("display_name", "Credentials")
                .put("kind", "key_value").put("metadata", JSONObject().put("centeral.access_scope", "account_only_v1")),
            JSONObject().put("operation", "seal_app_data").put("resource_id", resource).put("value", org.json.JSONArray()),
            JSONObject().put("operation", "kv_put").put("resource_id", resource).put("key", "device").put("value", org.json.JSONArray()),
            JSONObject().put("operation", "kv_get").put("resource_id", resource).put("key", "device"),
            JSONObject().put("operation", "open_app_data").put("resource_id", resource).put("value", org.json.JSONArray()),
        )
        requests.forEach { assertEquals("identity-only", access.dispatch(principal, owner, it.toString())) }
        assertTrue(store.state.entries.isEmpty())
        assertTrue(store.state.requests.isEmpty())
        assertEquals(0, native.requests)
    }

    @Test fun unavailablePackageCanOnlyRemoveExactSavedRemoteServicesAndReconcileOriginalRevision() {
        val store = Memory()
        val native = Native()
        val access = LocalIntegrationAccess(store, native)
        val target = LocalConnectionTarget("account", owner.accountId)
        val original = LocalConnectionRule(target, setOf("old.protocol"), setOf("original", "temporary"), true, true)
        val reduced = original.copy(tunnelIds = setOf("original"))
        val approved = access.confirm(access.review(owner, principal), setOf(LocalIntegrationScope.UseConnections),
            listOf(read()), connectionRules = listOf(original))
        native.packageUnavailable = true
        val review = access.reviewExisting(owner, principal.packageName)
        for (invalid in listOf(original, original.copy(tunnelIds = setOf("original", "new")),
            reduced.copy(allowIncoming = false), reduced.copy(protocols = setOf("new.protocol")),
            reduced.copy(target = LocalConnectionTarget("device", deviceId = "d".repeat(64))))) {
            assertThrows(IllegalStateException::class.java) { access.reduceSavedConnections(review, listOf(invalid)) }
        }
        assertThrows(IllegalStateException::class.java) {
            access.reduceSavedConnections(review.copy(expectedRevision = review.expectedRevision - 1), listOf(reduced))
        }
        assertEquals(listOf(approved), access.snapshot().entries)
        assertEquals(1, native.applies.size)
        native.loseApplyReply = true
        assertThrows(IllegalStateException::class.java) { access.reduceSavedConnections(review, listOf(reduced)) }
        val pending = access.snapshot().entries.single()
        assertTrue(pending.pending)
        assertEquals(approved.policy, pending.beforeConnectionReduction)
        assertEquals(approved.policy.copy(revision = pending.policy.revision, connectionRules = listOf(reduced)), pending.policy)
        native.loseApplyReply = false
        native.packageUnavailable = false
        native.principalNow = principal.copy(uid = principal.uid + 1)
        assertThrows(IllegalStateException::class.java) { access.reconcile(owner, principal, pending.policy.revision) }
        assertEquals(2, native.applies.size)
        native.packageUnavailable = true
        val reopened = LocalIntegrationAccess(store, native)
        val reconciled = reopened.reconcile(owner, principal, pending.policy.revision)
        assertEquals(pending.policy, reconciled.policy)
        assertFalse(reconciled.pending)
        assertNull(reconciled.beforeConnectionReduction)
        assertEquals(listOf(approved.policy, pending.policy, pending.policy), native.applies)
    }

    @Test fun nativeFolderCloseRequiresOriginalNonceWithoutNullOrCoercion() {
        val current = "a".repeat(32)
        var retireCalls = 0
        fun close(command: JSONObject, retained: String? = current) {
            requireNativeFolderCloseReservation(command, retained)
            retireCalls++
        }
        close(JSONObject().put("action", "close").put("reservation", current))
        assertEquals(1, retireCalls)
        for (requested in listOf<Any>(JSONObject.NULL, "b".repeat(32), "A".repeat(32), "", 17, org.json.JSONArray())) {
            assertThrows(IllegalArgumentException::class.java) {
                close(JSONObject().put("action", "close").put("reservation", requested))
            }
        }
        assertThrows(IllegalArgumentException::class.java) { close(JSONObject().put("action", "close")) }
        assertThrows(IllegalArgumentException::class.java) {
            close(JSONObject().put("action", "close").put("reservation", current), retained = null)
        }
        assertEquals(1, retireCalls)
    }

    @Test fun nativeFolderSessionRequiresTheSameAcknowledgedPrincipalAndNeverGrantsDataByItself() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        assertThrows(IllegalStateException::class.java) { access.nativeFolderSessionAuthorization(principal, owner) }
        val confirmed = access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        assertEquals(confirmed.policy, access.nativeFolderSessionAuthorization(principal, owner))
        assertEquals(0, native.requests)
        // The same policy still refuses writes and unrelated resource identities.
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("kv_put", "settings")) }
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("kv_get", "other")) }
        native.principalNow = principal.copy(uid = principal.uid + 1)
        assertThrows(IllegalStateException::class.java) { access.nativeFolderSessionAuthorization(principal, owner) }
        native.principalNow = principal
        native.ownerNow = owner.copy(providerGeneration = "e".repeat(64))
        assertThrows(IllegalStateException::class.java) { access.nativeFolderSessionAuthorization(principal, owner) }
        native.ownerNow = owner
        access.confirm(access.review(owner, principal), emptySet(), emptyList(), revoke = true)
        assertThrows(IllegalStateException::class.java) { access.nativeFolderSessionAuthorization(principal, owner) }
        assertEquals(0, native.requests)
    }

    @Test fun defaultDenyRecordsOnlyMetadataAndNeverDispatchesRegistrationOrAdmin() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        for (operation in listOf("register_app", "set_group_role", "create_device_invite", "open_session", "unregister_app")) {
            assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request(operation)) }
        }
        assertEquals(0, native.requests)
        assertEquals(1, store.state.requests.size)
        assertEquals("register_app", store.state.requests.single().operation)
        assertEquals("identity-only", access.dispatch(principal, null, request("get_identity")))
        assertEquals(0, native.applies.size)
    }

    @Test fun readPermissionDoesNotAuthorizeWriteSharingOrAnotherResource() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        assertEquals("native-owned-dispatch", access.dispatch(principal, owner, request("kv_get", "settings")))
        assertEquals("native-owned-dispatch", access.dispatch(principal, owner, request("open_app_data", "settings")))
        for (operation in listOf("seal_app_data", "kv_put", "share_resource", "register_resource")) {
            assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request(operation, "settings")) }
        }
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("kv_get", "other")) }
        assertEquals(2, native.requests)
    }

    @Test fun changedPublicKeyNeverReusesAnExistingGrant() {
        val grant = LocalIntegrationGrant(principal, owner.accountId, 1, false, emptySet(), listOf(read()))
        val changed = JSONObject(request("get_resource_access", "settings")).put("expected_public_key", "e".repeat(64))
        assertTrue(LocalIntegrationPolicy.decide(principal, owner, changed, grant, false) is LocalRequestAdmission.Denied)
    }

    @Test fun validOpaqueResourceIdsRetainExactUtf8Bytes() {
        for (id in listOf(" ", "extension/settings with spaces", "\u03bb\n\t", "\u03bb".repeat(512))) {
            val value = read(id)
            val state = LocalPermissionState(2, listOf(LocalGrantEntry(LocalIntegrationGrant(principal, owner.accountId,
                1, false, emptySet(), listOf(value)), false, owner.providerGeneration)))
            assertEquals(id, LocalPermissionCodec.decode(LocalPermissionCodec.encode(state)).entries.single().policy.resources.single().resourceId)
        }
        assertThrows(IllegalArgumentException::class.java) { read("") }
        assertThrows(IllegalArgumentException::class.java) { read("\u03bb".repeat(513)) }
    }

    @Test fun persistenceFailureBeforeNativeApplyMakesNoPermissionChange() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val review = access.review(owner, principal); store.failSave = true
        assertThrows(IllegalStateException::class.java) { access.confirm(review, emptySet(), listOf(read())) }
        assertTrue(native.applies.isEmpty()); assertTrue(store.state.entries.isEmpty())
    }

    @Test fun reviewOpenReportsPreparationFailureWithoutDiscardingDetail() {
        val store = Memory()
        val access = LocalIntegrationAccess(store, Native())
        fun openError() = localPermissionReviewOpenError(localPackageReviewResult { access.snapshot() }.exceptionOrNull())

        val fallback = "Could not open the permission review."
        val detail = "  Journal unreadable.\r\nCheck storage.  "
        for ((reason, expected) in listOf(null to fallback, "" to fallback, " \t\r\n\u2003" to fallback, detail to detail)) {
            store.loadFailure = java.io.IOException(reason)
            assertEquals(expected, openError())
        }
        store.loadFailure = null
        assertNull(openError())
        val cancelled = java.util.concurrent.CancellationException()
        store.loadFailure = cancelled
        assertSame(cancelled, assertThrows(java.util.concurrent.CancellationException::class.java) { openError() })
    }

    @Test fun reviewOpenKeepsPackageDiagnostics() {
        assertEquals(LocalPackageVerificationIssue.AppUnavailable.message,
            localPermissionReviewOpenError(android.content.pm.PackageManager.NameNotFoundException("raw package detail")))
        for (issue in LocalPackageVerificationIssue.entries) {
            assertEquals(issue.message, localPermissionReviewOpenError(LocalPackageVerificationException(issue)))
        }
    }

    @Test fun unconfirmedSharingSubmissionIsNotHiddenByItsStatusRead() {
        val approval = LocalSharingApproval("group-1", "reviewed", LocalSharingAction.Unshare,
            listOf(LocalSharingResource("settings", "d".repeat(64))))
        val unknown = "Permission submission was not confirmed. Refresh its status before another action."
        val detail = "  Provider changed.\r\nReview again.  "
        for ((reason, expected) in listOf(null to unknown, "" to unknown, " \t\r\n" to unknown, detail to detail)) {
            val store = Memory()
            val native = Native().apply { afterApply = { throw IllegalStateException(reason) } }
            val access = LocalIntegrationAccess(store, native)
            val review = access.review(owner, principal)
            val result = runCatching { access.confirm(review, emptySet(), emptyList(), sharingApprovals = listOf(approval)) }
            val status = runCatching { access.snapshot() }
            assertTrue(result.isFailure)
            assertTrue(status.getOrThrow().entries.single().pending)
            assertEquals(expected, localPermissionWorkError(result, status))
            store.loadFailure = IllegalStateException("Cannot read journal")
            assertEquals(expected, localPermissionWorkError(result, runCatching { access.snapshot() }))
            assertEquals(listOf(approval), native.applies.single().sharingApprovals)
        }
    }

    @Test fun acknowledgedPermissionActionAndUnreadableStatusAreDistinct() {
        val store = Memory()
        val native = Native()
        val access = LocalIntegrationAccess(store, native)
        val result = runCatching { access.confirm(access.review(owner, principal), emptySet(), listOf(read())) }
        assertFalse(result.getOrThrow().pending)
        assertNull(localPermissionWorkError(result, runCatching { access.snapshot() }))
        val unreadable = "Could not read the permission status after submission."
        val detail = "  Cannot read journal.\nCheck storage.  "
        for ((reason, expected) in listOf(null to unreadable, "" to unreadable, " \r\n" to unreadable, detail to detail)) {
            store.loadFailure = IllegalStateException(reason)
            assertEquals(expected, localPermissionWorkError(result, runCatching { access.snapshot() }))
        }
        assertEquals(1, native.applies.size)
    }

    @Test fun lostApplyReplyBlocksWorkAndReconcilesOnlyTheSameRevision() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        native.loseApplyReply = true
        assertThrows(IllegalStateException::class.java) { access.confirm(access.review(owner, principal), emptySet(), listOf(read())) }
        val pending = store.state.entries.single(); assertTrue(pending.pending)
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("kv_get", "settings")) }
        assertEquals(1, native.applies.size); assertEquals(0, native.requests)
        native.loseApplyReply = false
        access.reconcile(owner, principal, pending.policy.revision)
        assertEquals(native.applies[0], native.applies[1])
        assertFalse(store.state.entries.single().pending)
        assertThrows(IllegalStateException::class.java) { access.reconcile(owner, principal, pending.policy.revision + 1) }
    }

    @Test fun ownerChangeDuringApplyDoesNotPublishAReadyPermission() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        native.afterApply = { native.ownerNow = owner.copy(providerGeneration = "e".repeat(64)) }
        assertThrows(IllegalStateException::class.java) { access.confirm(access.review(owner, principal), emptySet(), listOf(read())) }
        assertTrue(store.state.entries.single().pending)
        assertThrows(IllegalStateException::class.java) { access.dispatch(principal, owner, request("kv_get", "settings")) }
        assertEquals(0, native.requests)
    }

    @Test fun knownReadyPolicyRestoresAfterProviderRestartWithoutNewApproval() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        val nextOwner = owner.copy(providerGeneration = "e".repeat(64)); native.ownerNow = nextOwner
        assertEquals("native-owned-dispatch", access.dispatch(principal, nextOwner, request("kv_get", "settings")))
        assertEquals(2, native.applies.size)
        assertEquals(native.applies[0], native.applies[1])
        assertEquals(nextOwner.providerGeneration, store.load().entries.single().appliedProviderGeneration)
    }

    private fun connectionRequest(service: String) = JSONObject().put("operation", "open_tunnel")
        .put("target", JSONObject().put("type", "account_device")
            .put("public_key", "1".repeat(64)).put("device_id", "2".repeat(64)))
        .put("tunnel_id", service).put("transport", "tcp").toString()

    @Test fun ownerDiscoveryRestoresOldPolicyWithoutConsumingUnreviewedConnectionRequest() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val ready = access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        assertThrows(SecurityException::class.java) {
            access.dispatch(principal, null, connectionRequest("new-review-service"), owner.accountId)
        }
        val before = store.load()
        assertEquals(1, before.requests.single().requestedConnections.size)
        val nextOwner = owner.copy(providerGeneration = "e".repeat(64)); native.ownerNow = nextOwner

        assertEquals("identity-only", access.dispatch(principal, nextOwner, request("list_devices")))

        val after = store.load()
        assertEquals(before.requests, after.requests)
        assertEquals(before.nextRevision, after.nextRevision)
        assertEquals(ready.policy, after.entries.single().policy)
        assertEquals(nextOwner.providerGeneration, after.entries.single().appliedProviderGeneration)
        assertFalse(after.entries.single().pending)
        assertEquals(listOf(ready.policy, ready.policy), native.applies)
        assertEquals(0, native.requests)
    }

    @Test fun acknowledgedExplicitReviewConsumesOnlyItsCapturedRequest() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        assertThrows(SecurityException::class.java) {
            access.dispatch(principal, null, connectionRequest("reviewed-service"), owner.accountId)
        }
        val review = access.review(owner, principal)
        val captured = checkNotNull(review.request)
        val other = captured.copy(principal = principal.copy(packageName = "org.example.other", uid = 20002))
        store.state = store.load().copy(requests = listOf(captured, other))

        access.confirm(review, emptySet(), listOf(read()))

        assertEquals(listOf(other), store.load().requests)
        assertEquals(captured, review.request)
        assertEquals(1, native.applies.size)
        assertEquals(0, native.requests)
    }

    @Test fun requestArrivingAfterAnEmptyReviewIsNotConsumedByItsSave() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val review = access.review(owner, principal)
        assertNull(review.request)
        assertThrows(SecurityException::class.java) {
            access.dispatch(principal, null, connectionRequest("later-service"), owner.accountId)
        }
        val later = store.load().requests

        access.confirm(review, emptySet(), listOf(read()))

        assertEquals(later, store.load().requests)
        assertNull(review.request)
    }

    @Test fun changedRequestScopeAtApplyAcknowledgmentDoesNotMatchCapturedReview() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        assertThrows(SecurityException::class.java) {
            access.dispatch(principal, null, connectionRequest("reviewed-service"), owner.accountId)
        }
        val review = access.review(owner, principal)
        val captured = checkNotNull(review.request)
        val later = localAccessRequest(principal, owner.accountId, JSONObject(connectionRequest("different-service")))
        assertNotEquals(captured, later)
        native.beforeApplyReceipt = { store.state = store.load().copy(requests = listOf(later)) }

        access.confirm(review, emptySet(), listOf(read()))

        assertEquals(listOf(later), store.load().requests)
        assertEquals(captured, review.request)
    }

    @Test fun unknownApplyReconciliationPreservesRequestWithoutAReviewToken() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        assertThrows(SecurityException::class.java) {
            access.dispatch(principal, null, connectionRequest("reviewed-service"), owner.accountId)
        }
        val review = access.review(owner, principal)
        val requests = store.load().requests
        native.loseApplyReply = true
        assertThrows(IllegalStateException::class.java) { access.confirm(review, emptySet(), listOf(read())) }
        assertEquals(requests, store.load().requests)
        val pending = store.load().entries.single()
        native.loseApplyReply = false

        access.reconcile(owner, principal, pending.policy.revision)

        assertEquals(requests, store.load().requests)
        assertFalse(store.load().entries.single().pending)
        assertEquals(pending.policy, store.load().entries.single().policy)
        assertEquals(2, native.applies.size)
    }

    @Test fun unknownPendingApplyIsNotAutomaticallyReplayedAfterRestart() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        native.loseApplyReply = true
        assertThrows(IllegalStateException::class.java) { access.confirm(access.review(owner, principal), emptySet(), listOf(read())) }
        val nextOwner = owner.copy(providerGeneration = "e".repeat(64)); native.ownerNow = nextOwner
        native.loseApplyReply = false
        assertThrows(SecurityException::class.java) { access.dispatch(principal, nextOwner, request("kv_get", "settings")) }
        assertEquals(1, native.applies.size); assertEquals(0, native.requests)
    }

    @Test fun cleanupAfterRestartDoesNotWaitForPermissionRestorationOrSendAStalePolicy() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        val nextOwner = owner.copy(providerGeneration = "e".repeat(64)); native.ownerNow = nextOwner
        native.beforeApplyReceipt = { error("Cleanup must not start or wait for Apply") }
        assertEquals("native-owned-dispatch", access.dispatch(principal, nextOwner, request("close_session")))
        assertEquals(1, native.applies.size)
        assertNull(native.lastRequestPolicy)
        assertFalse(store.load().entries.single().pending)
    }

    @Test fun bootstrapForAnExplicitOwnerRetainsBothBindingFields() {
        val native = Native(); val access = LocalIntegrationAccess(Memory(), native)
        assertEquals("identity-only", access.dispatch(principal, owner, request("list_devices")))
        assertEquals(0, native.requests)
        native.ownerNow = owner.copy(providerGeneration = "e".repeat(64))
        assertThrows(IllegalStateException::class.java) { access.dispatch(principal, owner, request("get_identity")) }
        assertThrows(IllegalStateException::class.java) { access.dispatch(principal, null, request("get_identity"), "f".repeat(64)) }
        // This verifies binding dispatch; actual current-device-only native projection is tested separately.
    }

    @Test fun cleanupCanReachNativeWhilePermissionApplyIsWaitingForDrain() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        native.beforeApplyReceipt = { entered.countDown(); check(release.await(10, java.util.concurrent.TimeUnit.SECONDS)) }
        val pool = java.util.concurrent.Executors.newFixedThreadPool(2)
        try {
            val review = access.review(owner, principal)
            val apply = pool.submit<LocalGrantEntry> { access.confirm(review, emptySet(), listOf(read())) }
            assertTrue(entered.await(10, java.util.concurrent.TimeUnit.SECONDS))
            val cleanup = pool.submit<String> { access.dispatch(principal, owner,
                JSONObject(request("close_session")).put("session_id", "owned").toString()) }
            assertEquals("native-owned-dispatch", cleanup.get(2, java.util.concurrent.TimeUnit.SECONDS))
            assertNull(native.lastRequestPolicy)
            assertFalse(apply.isDone)
            release.countDown()
            assertFalse(apply.get(10, java.util.concurrent.TimeUnit.SECONDS).pending)
        } finally { release.countDown(); pool.shutdownNow(); assertTrue(pool.awaitTermination(10, java.util.concurrent.TimeUnit.SECONDS)) }
    }

    @Test fun signerChangeCanRevokePendingApplyAndLateAcknowledgmentCannotRestoreIt() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        native.beforeApplyReceipt = { policy -> if (policy.revision == 1L) {
            entered.countDown(); check(release.await(10, java.util.concurrent.TimeUnit.SECONDS))
        } }
        val pool = java.util.concurrent.Executors.newSingleThreadExecutor()
        try {
            val review = access.review(owner, principal)
            val first = pool.submit<LocalGrantEntry> { access.confirm(review, emptySet(), listOf(read())) }
            assertTrue(entered.await(10, java.util.concurrent.TimeUnit.SECONDS))
            native.principalNow = principal.copy(signerSha256 = setOf("f".repeat(64)))
            val revoke = access.reviewExisting(owner, principal.packageName)
            val second = access.confirm(revoke, emptySet(), emptyList(), revoke = true)
            assertEquals(2L, second.policy.revision); assertTrue(second.policy.revoked)
            release.countDown()
            assertThrows(java.util.concurrent.ExecutionException::class.java) { first.get(10, java.util.concurrent.TimeUnit.SECONDS) }
            assertEquals(second, store.load().entries.single())
        } finally { release.countDown(); pool.shutdownNow(); assertTrue(pool.awaitTermination(10, java.util.concurrent.TimeUnit.SECONDS)) }
    }

    @Test fun staleReviewAndSignerReplacementCannotOverwriteTheCurrentGrant() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val first = access.review(owner, principal)
        access.confirm(first, emptySet(), listOf(read()))
        assertThrows(IllegalStateException::class.java) { access.confirm(first, setOf(LocalIntegrationScope.AccountAdmin), emptyList()) }
        val changed = principal.copy(signerSha256 = setOf("f".repeat(64))); native.principalNow = changed
        assertThrows(IllegalStateException::class.java) { access.dispatch(principal, owner, request("kv_get", "settings")) }
        assertThrows(SecurityException::class.java) { access.dispatch(changed, owner, request("kv_get", "settings")) }
        val replacement = access.confirm(access.review(owner, changed), emptySet(), listOf(read()))
        assertEquals(2L, replacement.policy.revision)
        assertEquals(1, store.state.entries.size)
        assertEquals(changed, store.state.entries.single().policy.principal)
    }

    @Test fun revokeBlocksNewWorkButRoutesOnlyExactCleanupToNativeOwnershipChecks() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        val revoked = access.confirm(access.review(owner, principal), emptySet(), emptyList(), revoke = true)
        assertTrue(revoked.policy.revoked)
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("kv_get", "settings")) }
        val close = JSONObject(request("close_session")).put("session_id", "existing-owned-id").toString()
        assertEquals("native-owned-dispatch", access.dispatch(principal, owner, close))
        val remove = JSONObject(request("remove_tunnel")).put("tunnel_id", "existing-owned-service").toString()
        assertEquals("native-owned-dispatch", access.dispatch(principal, owner, remove))
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, request("session_write")) }
        assertEquals(2, native.requests)
        // This verifies routing, not that the stub proved native session/publication ownership.
    }

    @Test fun folderScopeCommitsThreeExactResourcesAsOnePolicy() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val bundle = listOf("files", "manifest", "entries").mapIndexed { i, suffix ->
            read("sync/${"1".repeat(32)}/$suffix").copy(expectedPublicKey = (i + 1).toString().repeat(64))
        }
        access.confirm(access.review(owner, principal), emptySet(), bundle)
        assertEquals(1, native.applies.size)
        assertEquals(bundle, native.applies.single().resources)
        assertEquals(bundle, store.load().entries.single().policy.resources)
    }

    @Test fun userCanRevokeRetainedPermissionAfterInstalledSignerChanges() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        native.principalNow = principal.copy(signerSha256 = setOf("f".repeat(64)))
        val review = access.reviewExisting(owner, principal.packageName)
        val revoked = access.confirm(review, emptySet(), emptyList(), revoke = true)
        assertTrue(revoked.policy.revoked)
        assertEquals(principal, revoked.policy.principal)
        assertEquals(2L, revoked.policy.revision)
    }

    @Test fun corruptUnknownOrOverflowJournalNeverBecomesEmptyState() {
        for (text in listOf("not json", "{\"version\":5,\"next_revision\":1,\"entries\":[],\"requests\":[]}",
            "{\"version\":1,\"next_revision\":1e80,\"entries\":[],\"requests\":[]}",
            "{\"version\":1,\"next_revision\":1,\"entries\":[],\"requests\":[],\"extra\":true}")) {
            assertThrows("Expected journal rejection for $text", Exception::class.java) { LocalPermissionCodec.decode(text) }
        }
    }

    @Test fun preparationCannotSeedOldChoicesUnderANewerReviewRevision() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val absent = access.snapshot().entries.singleOrNull()
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        assertFalse(localPermissionEntryMatchesReview(absent, access.review(owner, principal)))
        val displayed = access.snapshot().entries.single()
        access.confirm(access.review(owner, principal), setOf(LocalIntegrationScope.GroupAdmin), emptyList())
        val newReview = access.review(owner, principal)
        assertFalse(localPermissionEntryMatchesReview(displayed, newReview))
        assertTrue(localPermissionEntryMatchesReview(access.snapshot().entries.single(), newReview))
        assertEquals(2, native.applies.size)
    }

    @Test fun failedStaleDialogCannotRebaseOrApplyAgainstTheConcurrentRevision() {
        val store = Memory(); val native = Native(); val access = LocalIntegrationAccess(store, native)
        val rendered = access.review(owner, principal)
        val gate = LocalPermissionReviewGate(rendered)
        access.confirm(access.review(owner, principal), emptySet(), listOf(read()))
        assertTrue(gate.begin())
        assertThrows(IllegalStateException::class.java) {
            access.confirm(gate.review, setOf(LocalIntegrationScope.AccountAdmin), emptyList())
        }
        gate.complete()
        assertFalse(gate.begin())
        assertEquals(0L, gate.review.expectedRevision)
        assertEquals(1, native.applies.size)
        assertEquals(emptySet<LocalIntegrationScope>(), store.load().entries.single().policy.scopes)
        val fresh = LocalPermissionReviewGate(access.review(owner, principal))
        assertEquals(1L, fresh.review.expectedRevision)
        assertTrue(fresh.begin())
        access.confirm(fresh.review, emptySet(), listOf(read()))
        fresh.complete()
        assertEquals(2, native.applies.size)
    }

    @Test fun dialogGateRetriesOnlyAfterExplicitPreadmissionRejection() {
        val review = LocalPermissionReview(owner, principal, 0)
        val rejected = LocalPermissionReviewGate(review)
        assertTrue(rejected.begin()); assertFalse(rejected.begin())
        rejected.notAdmitted(); assertTrue(rejected.begin())
        rejected.complete(); assertFalse(rejected.begin())
        val unknown = LocalPermissionReviewGate(review)
        assertTrue(unknown.begin()); unknown.complete()
        assertFalse(unknown.begin())
        assertThrows(IllegalStateException::class.java) { unknown.notAdmitted() }
    }

    @Test fun packageVerificationReportsOnlyTheFailedStageAndNeverAdmitsASavedPrincipal() {
        fun resolve(uid: Int? = principal.uid, expected: Int? = principal.uid,
            packages: Array<String>? = arrayOf(principal.packageName), signers: Set<String> = principal.signerSha256) =
            resolveLocalPackageIdentity(principal.packageName, expected, uid, { packages }, { signers })
        fun issue(resolve: () -> LocalPackagePrincipal) =
            (observeLocalPackage(resolve) as LocalPackageVerification.Unavailable).issue
        assertEquals(LocalPackageVerification.Verified(principal), observeLocalPackage { resolve() })
        for (resolver in listOf<() -> LocalPackagePrincipal>(
            { resolve(uid = null) }, { resolve(uid = -1) }, { resolve(expected = principal.uid + 1) },
            { resolve(packages = null) }, { resolve(packages = arrayOf("other.app")) },
        )) assertEquals(LocalPackageVerificationIssue.IdentityUnavailable, issue(resolver))
        for (signers in listOf(emptySet(), setOf("invalid"), (0..8).map { it.toString(16).padStart(64, '0') }.toSet())) {
            assertEquals(LocalPackageVerificationIssue.SigningIdentityUnavailable, issue { resolve(signers = signers) })
        }
        assertEquals(LocalPackageVerificationIssue.AppUnavailable,
            issue { throw android.content.pm.PackageManager.NameNotFoundException("private detail") })
        assertEquals(LocalPackageVerificationIssue.VerificationUnavailable,
            issue { throw IllegalArgumentException("not necessarily a signer failure") })
        assertEquals(LocalPackageVerificationIssue.VerificationUnavailable,
            issue { throw SecurityException("private OS error") })
        val cancelled = java.util.concurrent.CancellationException("cancelled")
        assertSame(cancelled, assertThrows(java.util.concurrent.CancellationException::class.java) {
            observeLocalPackage { throw cancelled }
        })
        assertSame(cancelled, assertThrows(java.util.concurrent.CancellationException::class.java) {
            localPackageReviewResult { observeLocalPackage { throw cancelled } }
        })
        val fatal = AssertionError("must not become display text")
        assertSame(fatal, assertThrows(AssertionError::class.java) {
            localPackageReviewResult { observeLocalPackage { throw fatal } }
        })
        val classified = LocalPackageVerificationException(LocalPackageVerificationIssue.IdentityUnavailable)
        assertSame(classified, localPackageReviewResult<LocalPackagePrincipal> { throw classified }.exceptionOrNull())
        var dispatched = false
        assertThrows(SecurityException::class.java) {
            dispatchLocalIntegrationCaller(principal.packageName, principal.packageName, principal.uid,
                10000, "com.smallthingz.centeral", {}, { _, _ -> resolve(signers = emptySet()) },
                { dispatched = true }, { dispatched = true })
        }
        assertFalse(dispatched)
    }

    @Test fun dangerousPermissionAndActualBinderPrincipalPrecedeExternalDispatch() {
        var checks = 0; var dispatches = 0; var granted = false
        fun call(uid: Int = principal.uid, name: String = principal.packageName, claimed: String = name) = dispatchLocalIntegrationCaller(
            name, claimed, uid, 10000, "com.smallthingz.centeral", {
                checks++; if (!granted) throw SecurityException("permission denied")
            }, { pkg, actualUid -> principal.copy(packageName = pkg, uid = actualUid) },
            { "internal" }, { dispatches++; "external" },
        )
        assertThrows(SecurityException::class.java) { call() }
        granted = true; assertEquals("external", call())
        granted = false; assertThrows(SecurityException::class.java) { call() }
        assertThrows(SecurityException::class.java) { call(claimed = "com.smallthingz.centeral") }
        assertThrows(SecurityException::class.java) { call(uid = 10000) }
        assertEquals(1, dispatches); assertEquals(4, checks)
        assertEquals("internal", call(uid = 10000, name = "com.smallthingz.centeral"))
    }
}
