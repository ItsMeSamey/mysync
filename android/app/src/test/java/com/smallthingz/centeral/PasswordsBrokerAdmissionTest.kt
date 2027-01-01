package com.smallthingz.centeral

import android.net.Uri
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35], application = android.app.Application::class)
class PasswordsBrokerAdmissionTest {
    private val account = "a".repeat(64)
    private val principal = LocalPackagePrincipal(PASSWORDS_PACKAGE, 12345, setOf("b".repeat(64)))
    private val resource = LocalResourceGrant(PASSWORDS_RESOURCE, "c".repeat(64), true, true, false)
    private val rule = LocalConnectionRule(LocalConnectionTarget("device", deviceId = "d".repeat(64)),
        setOf(PASSWORDS_REVIEW), emptySet(), false, true)

    @Test fun strictLegacyMethodAndUriShapes() {
        assertTrue(checkedPasswordsCall("identity", null, false))
        assertTrue(checkedPasswordsCall("unlockedSession", null, false))
        assertTrue(checkedPasswordsCall("probeArm", null, false))
        assertTrue(checkedPasswordsCall("probeClear", null, false))
        assertEquals(PasswordsCallKind.Identity, passwordsCallKind("identity", null, false))
        assertEquals(PasswordsCallKind.ResumeUnavailable, passwordsCallKind("unlockedSession", null, false))
        assertEquals(PasswordsCallKind.ProbeUnavailable, passwordsCallKind("probeArm", null, false))
        assertFalse(checkedPasswordsCall("identity", "other", false))
        assertFalse(checkedPasswordsCall("identity", null, true))
        assertFalse(checkedPasswordsCall("get_identity", null, false))
        val base = "content://app.itsmesamey.mysync.passwords"
        assertEquals(account, passwordsSyncAccount(Uri.parse("$base/sync/$account"), "rw"))
        for (uri in listOf("$base/probe/$account", "$base/sync/$account?x=1", "$base/sync/$account/",
            "$base/sync%2f$account", "$base/sync/$account/extra", "content://org.smallthingz.mypass.passwords/sync/$account", "content://com.smallthingz.centeral.passwords/sync/$account")) {
            assertNull(passwordsSyncAccount(Uri.parse(uri), "rw"))
        }
        assertNull(passwordsSyncAccount(Uri.parse("$base/sync/$account"), "r"))
        assertNull(passwordsSyncAccount(Uri.parse("$base/sync/${"A".repeat(64)}"), "rw"))
    }

    @Test fun pinnedOriginalSigningIdentityOnly() {
        val valid = principal.copy(signerSha256 = setOf(PASSWORDS_SIGNER_SHA256))
        assertTrue(isPinnedPasswordsPrincipal(valid))
        assertFalse(isPinnedPasswordsPrincipal(principal))
        assertFalse(isPinnedPasswordsPrincipal(valid.copy(packageName = "org.smallthingz.mypass")))
        assertFalse(isPinnedPasswordsPrincipal(valid.copy(signerSha256 = valid.signerSha256 + "f".repeat(64))))
    }

    @Test fun exactExclusiveGrantOnly() {
        val correct = LocalIntegrationGrant(principal, account, 1, false,
            setOf(LocalIntegrationScope.PasswordsSync), listOf(resource), listOf(rule))
        assertTrue(isExactPasswordsGrant(correct))
        // Central's native validation independently rejects these. A Kotlin
        // constructor may also reject them after the merge guard is wired.
        val bad = listOf<() -> LocalIntegrationGrant>(
            { correct.copy(scopes = correct.scopes + LocalIntegrationScope.UseConnections) },
            { correct.copy(principal = principal.copy(packageName = "org.smallthingz.mypass")) },
            { correct.copy(resources = listOf(resource.copy(share = true))) },
            { correct.copy(connectionRules = listOf(rule.copy(allowIncoming = true))) },
            { correct.copy(connectionRules = listOf(rule.copy(protocols = setOf("other")))) },
            { correct.copy(connectionRules = listOf(rule.copy(tunnelIds = setOf("other")))) },
            { correct.copy(resources = emptyList()) },
        )
        for (build in bad) assertFalse(runCatching { isExactPasswordsGrant(build()) }.getOrDefault(false))
    }
    @Test fun pendingPolicyFenceRejectsOlderRevisionAndNeverRetiresAnotherOwner() {
        val old = LocalProviderOwner(account, "1".repeat(64))
        val successor = LocalProviderOwner(account, "2".repeat(64))
        val fence = PasswordsAdmissionFence()
        assertTrue(fence.allows(old, 1))
        fence.retire(old, 2)
        assertFalse(fence.allows(old, 1))
        assertFalse(fence.allows(old, 2)) // Pending same revision is not ready.
        fence.acknowledged(old, 2)
        assertTrue(fence.allows(old, 2))
        fence.retire(old, 2) // Duplicate immutable acknowledged revision.
        assertTrue(fence.allows(old, 2))
        assertTrue(fence.allows(successor, 1))
        fence.retire(old, 1) // Late predecessor event cannot lower the floor.
        assertFalse(fence.allows(old, 1))
        fence.retire(successor, 3)
        fence.acknowledged(successor, 2) // Delayed old ACK cannot release Pending.
        assertTrue(fence.allows(old, 2))
        assertFalse(fence.allows(successor, 2))
        assertFalse(fence.allows(successor, 3))
        fence.acknowledged(successor, 3)
        assertTrue(fence.allows(successor, 3))
        fence.reset()
        assertTrue(fence.allows(old, 1))
    }

}
