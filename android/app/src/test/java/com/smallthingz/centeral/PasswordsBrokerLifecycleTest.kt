package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import java.io.FileNotFoundException
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35], application = android.app.Application::class)
class PasswordsBrokerLifecycleTest {
    private val account = "a".repeat(64)
    @Test fun stoppedOrSupersededFgsCannotReadmitOldAccount() {
        val old = PasswordsBrokerRuntime.start()
        try {
            assertFalse(PasswordsBrokerRuntime.permitsAccount(account))
            old.accountChanged(account, 1)
            assertTrue(PasswordsBrokerRuntime.permitsAccount(account))
            val new = PasswordsBrokerRuntime.start()
            try {
                val other = "e".repeat(64)
                new.accountChanged(other, 2)
                old.accountChanged(account, 3)
                old.close()
                assertFalse(PasswordsBrokerRuntime.permitsAccount(account))
                assertTrue(PasswordsBrokerRuntime.permitsAccount(other))
                new.accountChanged(null, 4)
                assertFalse(PasswordsBrokerRuntime.permitsAccount(other))
            } finally { new.close() }
        } finally { old.close() }
    }

    @Test fun grantReadBeforePendingRevocationCannotOpenLateOnOriginalOwner() {
        val principal = LocalPackagePrincipal(PASSWORDS_PACKAGE, 12345, setOf(PASSWORDS_SIGNER_SHA256))
        val owner = LocalProviderOwner(account, "1".repeat(64))
        val successor = LocalProviderOwner(account, "2".repeat(64))
        val grant = LocalIntegrationGrant(principal, account, 1, false,
            setOf(LocalIntegrationScope.PasswordsSync),
            listOf(LocalResourceGrant(PASSWORDS_RESOURCE, "c".repeat(64), true, true, false)))
        val session = PasswordsBrokerRuntime.start()
        try {
            session.accountChanged(account, 1)
            val installation = LocalPackageInstallation(principal, 100, 200, 4, null)
            val old = PasswordsAuthorization(owner, grant, checkNotNull(PasswordsBrokerRuntime.capture(owner)), installation)
            val newerOwner = PasswordsAuthorization(successor, grant,
                checkNotNull(PasswordsBrokerRuntime.capture(successor)), installation)
            assertTrue(PasswordsBrokerRuntime.matches(old))
            // This callback occurs after journal Pending, before native Apply.
            PasswordsBrokerRuntime.retirePolicy(owner, grant.copy(revision = 2,
                revoked = true, scopes = emptySet(), resources = emptyList()))
            assertFalse(PasswordsBrokerRuntime.matches(old))
            assertThrows(FileNotFoundException::class.java) {
                PasswordsBrokerRuntime.open(RuntimeEnvironment.getApplication(), old)
            }
            assertTrue(PasswordsBrokerRuntime.matches(newerOwner))
            // Same-revision re-application on the reviewed owner is permitted.
            val renewed = old.copy(grant = grant.copy(revision = 3))
            PasswordsBrokerRuntime.retirePolicy(owner, renewed.grant)
            assertFalse(PasswordsBrokerRuntime.matches(renewed))
            PasswordsBrokerRuntime.acknowledgePolicy(owner, renewed.grant)
            assertTrue(PasswordsBrokerRuntime.matches(renewed))
            session.accountChanged(account, 2)
            assertFalse(PasswordsBrokerRuntime.matches(renewed))
        } finally { session.close() }
    }

}
