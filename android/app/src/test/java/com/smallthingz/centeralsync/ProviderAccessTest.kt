package com.smallthingz.centeralsync

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import android.content.pm.ProviderInfo
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ProviderAccessTest {
    private lateinit var context: Application

    @Before fun prepare() {
        context = RuntimeEnvironment.getApplication()
        shadowOf(context).denyPermissions(ProviderAccess.PERMISSION)
        context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
    }

    private fun installProvider() {
        shadowOf(context.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
    }

    @Test fun deniedAccessNeverStartsRemoteOperation() {
        installProvider()
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            runBlocking { ProviderAccess.withAccess(context) { calls++ } }
        }
        assertEquals(0, calls)
        assertFalse(ProviderAccess.read(context).allowed)
    }

    @Test fun grantedPermissionWithoutProviderDoesNotStartRemoteOperation() {
        shadowOf(context).grantPermissions(ProviderAccess.PERMISSION)
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            runBlocking { ProviderAccess.withAccess(context) { calls++ } }
        }
        assertEquals(0, calls)
    }

    @Test fun retryUsesActualGrantThenRefusesRevocationDespitePreviouslyAllowedState() {
        installProvider()
        assertFalse(ProviderAccess.read(context).allowed)
        shadowOf(context).grantPermissions(ProviderAccess.PERMISSION)
        val oldAllowedState = ProviderAccess.read(context)
        var calls = 0
        runBlocking { ProviderAccess.withAccess(context) { calls++ } }
        shadowOf(context).denyPermissions(ProviderAccess.PERMISSION)
        assertTrue(oldAllowedState.allowed)
        assertThrows(IllegalStateException::class.java) {
            runBlocking { ProviderAccess.withAccess(context) { calls++ } }
        }
        assertEquals(1, calls)
    }

    @Test fun discoveryFailurePreventsSyncAndRetryMaintainsOrder() {
        val events = mutableListOf<String>()
        assertThrows(IllegalStateException::class.java) {
            runBlocking { ProviderAccess.discoverThenSync({ events.add("failed discovery"); error("closed provider") },
                { events.add("sync") }) }
        }
        assertEquals(listOf("failed discovery"), events)
        runBlocking { ProviderAccess.discoverThenSync({ events.add("discovery") }, { events.add("sync") }) }
        assertEquals(listOf("failed discovery", "discovery", "sync"), events)
    }

    @Test fun deniedBackgroundErrorIsVisibleWithoutTouchingSavedSets() {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        prefs.edit().putString("sets", "existing configuration").commit()
        ProviderAccess.persistError(context, "Grant Centeral access")
        assertEquals("Grant Centeral access", prefs.getString("last_error", null))
        assertEquals("existing configuration", prefs.getString("sets", null))
    }

    @Test fun recoveredAccessWithNoSetsPreservesUnrelatedSyncError() {
        installProvider()
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        ProviderAccess.persistError(context, "Unrelated sync failure")
        assertEquals(androidx.work.ListenableWorker.Result.retry(), runBlocking { runSyncWork(context) })
        assertNotNull(prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
        shadowOf(context).grantPermissions(ProviderAccess.PERMISSION)
        assertEquals(androidx.work.ListenableWorker.Result.success(), runBlocking { runSyncWork(context) })
        assertNull(prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
        assertEquals("Unrelated sync failure", SyncRepository(context).lastError())
    }

    @Test fun workerPreparationFailureStillPersistsItsUnownedError() {
        installProvider()
        shadowOf(context).grantPermissions(ProviderAccess.PERMISSION)
        val result = runBlocking { runSyncWork(context, prepare = { error("Repository construction failed") }) }
        assertEquals(androidx.work.ListenableWorker.Result.retry(), result)
        assertEquals("Repository construction failed", SyncRepository(context).lastError())
    }

    @Test fun delayedWorkerDenialCannotReappearAfterNewerAllowedObservation() {
        installProvider()
        val denial = assertThrows(ProviderAccessException::class.java) { ProviderAccess.requireAllowed(context) }
        shadowOf(context).grantPermissions(ProviderAccess.PERMISSION)
        ProviderAccess.requireAllowed(context)
        ProviderAccess.persistWorkerError(context, denial)
        assertNull(SyncRepository(context).lastError())
        ProviderAccess.persistWorkerError(context, IllegalStateException("Later sync failure"))
        assertEquals("Later sync failure", SyncRepository(context).lastError())
    }

    @Test fun failedAccessStatusPersistenceRestoresPriorKeyAndIsNotAnAlreadyRecordedDenial() {
        installProvider()
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().putString(ProviderAccess.ACCESS_ERROR_KEY, "Earlier access failure").commit())
        val failing = FailOneStringCommit(prefs).apply { failNext = true }
        val wrapped = object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String?, mode: Int) = failing
        }
        val failure = assertThrows(IllegalStateException::class.java) { ProviderAccess.requireAllowed(wrapped) }
        assertFalse(failure is ProviderAccessException)
        assertEquals("Earlier access failure", prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
        ProviderAccess.persistWorkerError(context, failure)
        assertEquals("Cannot save Centeral access status", prefs.getString("last_error", null))
    }

    @Test fun failedAccessErrorPersistenceReportsFailureAndRestoresOldCache() {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        prefs.edit().putString("last_error", "previous error").commit()
        val failing = FailOneStringCommit(prefs).apply { failNext = true }
        val wrapped = object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String?, mode: Int) = failing
        }
        assertThrows(IllegalStateException::class.java) { ProviderAccess.persistError(wrapped, "permission denied") }
        assertEquals("previous error", prefs.getString("last_error", null))
    }
}
