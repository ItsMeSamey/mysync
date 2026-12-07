package com.smallthingz.centeralsync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DiscoveryErrorTest {
    private lateinit var context: Context
    private lateinit var prefs: SharedPreferences
    private lateinit var provider: DiscoveryProvider
    private lateinit var repository: SyncRepository

    @Before fun prepare() {
        context = RuntimeEnvironment.getApplication()
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().clear().commit())
        provider = DiscoveryProvider()
        provider.attachInfo(context, ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            exported = true
        })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, provider)
        repository = SyncRepository(context)
    }

    private fun failDiscovery(operation: String = "list_resources") {
        provider.failedOperation = operation
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.discover() } }
        assertEquals("Failed $operation", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertFalse(repository.busy.value)
        provider.failedOperation = null
    }

    @Test fun zeroSetDiscoveryRetryClearsItsFailureAfterRepositoryRecreation() {
        for (operation in listOf("list_groups", "list_resources")) {
            provider.failedOperation = operation
            var syncCalled = false
            assertThrows(IllegalStateException::class.java) {
                runBlocking { ProviderAccess.discoverThenSync({ repository.discover() }, { syncCalled = true; repository.syncAll() }) }
            }
            assertFalse(syncCalled)
            assertTrue(repository.sets().isEmpty())
            assertFalse(repository.busy.value)
            repository = SyncRepository(context)
            assertEquals("Failed $operation", repository.lastError())
            provider.failedOperation = null
            provider.events.clear()
            runBlocking {
                ProviderAccess.discoverThenSync({
                    val found = repository.discover()
                    assertEquals("get_identity", provider.events.last()) // Before the separate zero-set sync stage.
                    assertEquals(listOf(Group("g", "Group")), found.groups)
                    assertEquals(listOf(AvailableSet("a".repeat(32), "Shared", accountId = TEST_SYNC_ACCOUNT, canWrite = true)), found.available)
                }, { repository.syncAll() })
            }
            // Successful discovery rechecks its pinned Provider owner after owned cleanup.
            assertEquals(listOf("get_identity", "get_identity", "get_identity", "register_app", "list_groups", "list_resources",
                "get_resource_access", "get_resource_access", "get_resource_access", "get_identity"), provider.events)
            assertNull(repository.lastError())
            assertFalse(repository.busy.value)
        }
    }

    @Test fun discoveryReportsNewSpaceSharingFromCurrentAccountMembership() {
        fun member(key: String, role: String) = JSONObject().put("public_key", key).put("role", role)
        fun group(id: String, members: JSONArray? = null) = JSONObject().put("id", id).put("name", id).apply {
            if (members != null) put("members", members)
        }
        provider.groups = JSONArray()
            .put(group("admin", JSONArray().put(member(TEST_SYNC_ACCOUNT.uppercase(), "admin"))))
            .put(group("member", JSONArray().put(member(TEST_SYNC_ACCOUNT, "member"))))
            .put(group("missing-metadata"))
            .put(group("other-admin", JSONArray().put(member(TEST_OTHER_ACCOUNT, "admin"))))
            .put(group("ambiguous-member", JSONArray()
                .put(member(TEST_SYNC_ACCOUNT, "admin")).put(member(TEST_SYNC_ACCOUNT.uppercase(), "member"))))

        val found = runBlocking { repository.discover() }

        assertEquals(TEST_SYNC_ACCOUNT, found.accountId)
        assertEquals(listOf(
            Group("admin", "admin", canShareNewSpace = true),
            Group("member", "member"),
            Group("missing-metadata", "missing-metadata"),
            Group("other-admin", "other-admin"),
            Group("ambiguous-member", "ambiguous-member"),
        ), found.groups)
        assertNull(repository.lastError())
        assertFalse(repository.busy.value)
    }

    @Test fun recoveryPreservesUnrelatedErrorAndConcurrentWorkerWrite() {
        ProviderAccess.persistError(context, "Unrelated sync failure")
        failDiscovery()
        runBlocking { repository.discover() }
        assertEquals("Unrelated sync failure", repository.lastError())
        failDiscovery()
        provider.beforeResources = { ProviderAccess.persistError(context, "Later background failure") }
        runBlocking { repository.discover() }
        assertEquals("Later background failure", prefs.getString("last_error", null))
        assertNull(prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals("Later background failure\nTemporary failure", repository.lastError("Temporary failure"))
    }

    @Test fun successfulGroupsCannotClearFailureBeforeResourcesAlsoSucceed() {
        ProviderAccess.persistError(context, "Unrelated sync failure")
        failDiscovery("list_groups")
        provider.failedOperation = "list_resources"
        provider.beforeResources = {
            assertTrue(repository.busy.value)
            assertEquals("Failed list_groups", prefs.getString(DISCOVERY_ERROR_KEY, null))
        }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.discover() } }
        assertEquals("Failed list_resources", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals("Unrelated sync failure", prefs.getString("last_error", null))
        assertFalse(repository.busy.value)
    }

    @Test fun cancellationAfterProviderReplyPreservesErrorsAndReleasesBusy() {
        ProviderAccess.persistError(context, "Unrelated sync failure")
        failDiscovery()
        assertThrows(CancellationException::class.java) {
            runBlocking {
                val owner = currentCoroutineContext()[Job]!!
                provider.beforeResources = { owner.cancel(CancellationException("Cancelled retry")) }
                repository.discover()
            }
        }
        assertEquals("Failed list_resources", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals("Unrelated sync failure", prefs.getString("last_error", null))
        assertFalse(repository.busy.value)
    }

    @Test fun failedDurableClearCannotReportDiscoveryRecovery() {
        failDiscovery()
        val failing = FailOneStringCommit(prefs).apply { failNext = true }
        repository = SyncRepository(object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = failing
        })
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.discover() } }
        assertEquals("Cannot save discovery result", repository.lastError())
        assertFalse(repository.busy.value)
    }

    private class DiscoveryProvider : ContentProvider() {
        var failedOperation: String? = null
        var beforeResources: () -> Unit = {}
        var groups = JSONArray().put(JSONObject().put("id", "g").put("name", "Group"))
        val events = mutableListOf<String>()
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            check(extras?.getString("app_id") == CenteralClient.APP_ID)
            val operation = JSONObject(extras!!.getString("request")!!).getString("operation")
            when (method) {
                "request" -> {
                    check(operation == "get_identity")
                    check(extras.getString("expected_account") == null)
                    check(extras.getString("expected_provider_generation") == null)
                }
                "request_for_account" -> {
                    check(operation == "get_identity")
                    check(extras.getString("expected_account") == TEST_SYNC_ACCOUNT)
                    check(extras.getString("expected_provider_generation") == null)
                }
                "request_for_owner" -> {
                    check(extras.getString("expected_account") == TEST_SYNC_ACCOUNT)
                    check(extras.getString("expected_provider_generation") == TEST_SYNC_PROVIDER_GENERATION)
                }
                else -> error("Unexpected test IPC method: $method")
            }
            events += operation
            if (operation == "list_resources") beforeResources()
            if (operation == failedOperation) error("Failed $operation")
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", TEST_SYNC_ACCOUNT)
                "register_app" -> JSONObject.NULL
                "list_groups" -> groups
                "list_resources" -> syncFixtureResources(context!!, mapOf("a".repeat(32) to "Shared"))
                "get_resource_access" -> syncFixtureAccess(JSONObject(extras.getString("request")!!),
                    syncFixtureResources(context!!, mapOf("a".repeat(32) to "Shared")))
                else -> error("Unexpected request: $operation")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", syncFixtureResult(operation))
                    .put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).put("data", data).toString())
            }
        }
    }
}
