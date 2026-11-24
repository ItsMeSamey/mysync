package com.smallthingz.centeralsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import androidx.work.ListenableWorker.Result
import java.io.IOException
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.After
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncOperationLeaseAndroidTest {
    private lateinit var application: Application
    private lateinit var endpoint: EmptyEndpoint
    private lateinit var documents: EmptyDocuments
    private val tree = DocumentsContract.buildTreeDocumentUri("lease.documents", "root")
    private val setId = "1234567890abcdef1234567890abcdef"
    private val account = "a".repeat(64)

    @Before fun prepare() {
        // Custom-shadow counters can outlive a Robolectric test sandbox.
        assertSocketCleanup()
        ShadowSyncLocalSocket.reset()
        application = RuntimeEnvironment.getApplication()
        application.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "LeaseTestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        endpoint = EmptyEndpoint(account).also {
            it.attachInfo(application, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, it)
        }
        documents = EmptyDocuments().also {
            it.attachInfo(application, ProviderInfo().apply {
                authority = "lease.documents"; exported = true; grantUriPermissions = true
            })
            ShadowContentResolver.registerProviderInternal("lease.documents", it)
        }
    }

    @After fun assertSocketCleanup() {
        assertTrue("A test retained a sync coordination socket", ShadowSyncLocalSocket.boundNames().isEmpty())
        val (created, closed) = ShadowSyncLocalSocket.counts()
        assertEquals("A test left a sync coordination descriptor open", created, closed)
    }

    private fun saveFolder(): String {
        val raw = JSONArray().put(JSONObject()
            .put("id", setId).put("name", "Owned empty folder").put("tree_uri", tree.toString())
            .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", account)).toString()
        assertTrue(application.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().putString("sets", raw).commit())
        return raw
    }

    @Test fun defaultAndroidWrapperUsesFixedAbstractNameAndClosesRejectedDescriptor() {
        val firstFactory = SyncOperationLeaseFactory()
        val secondFactory = SyncOperationLeaseFactory()
        val first = firstFactory.acquire()
        try {
            assertEquals(setOf(SYNC_OPERATION_SOCKET_NAME), ShadowSyncLocalSocket.boundNames())
            assertThrows(IOException::class.java) { secondFactory.acquire() }
            assertEquals(2 to 1, ShadowSyncLocalSocket.counts())
            assertEquals(setOf(SYNC_OPERATION_SOCKET_NAME), ShadowSyncLocalSocket.boundNames())
        } finally {
            first.close()
        }
        secondFactory.acquire().close()
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        assertEquals(3 to 3, ShadowSyncLocalSocket.counts())
    }

    @Test fun ordinaryWorkerRetriesWithoutProviderOrFolderIOThenSucceedsAfterForeignOwnerCloses() {
        val saved = saveFolder()
        val preferences = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val foreignOwner = SyncOperationLeaseFactory().acquire()
        try {
            // The shadow models the foreign process; this is not a cross-UID kernel test.
            assertEquals(Result.retry(), runBlocking { runSyncWork(application) })
            assertEquals(saved, preferences.getString("sets", null))
            assertFalse(preferences.contains("origin"))
            assertFalse(preferences.contains("manifest.$setId"))
            assertTrue(endpoint.operations.isEmpty())
            assertEquals(0, documents.queries)
            assertTrue(SyncRepository(application).lastError().orEmpty().contains("coordination lock"))
            assertFalse(SyncRepository(application).busy.value)
        } finally {
            foreignOwner.close()
        }
        assertEquals(Result.success(), runBlocking { runSyncWork(application) })
        assertTrue(documents.queries > 0)
        assertTrue(endpoint.operations.contains("get_resource_access"))
        assertFalse(endpoint.operations.any { it in setOf("file_put", "file_delete", "kv_put", "log_append") })
        assertTrue(SyncRepository(application).sets().single().lastSyncMs > 0)
        assertNotNull(preferences.getString("manifest.$setId", null))
        assertNull(SyncRepository(application).lastError())
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        assertEquals(ShadowSyncLocalSocket.counts().first, ShadowSyncLocalSocket.counts().second)
    }

    @Test fun directSyncAndRemovalCannotPassTheForeignOwner() {
        val saved = saveFolder()
        val repository = SyncRepository(application)
        val set = repository.sets().single()
        val foreignOwner = SyncOperationLeaseFactory().acquire()
        try {
            assertThrows(IOException::class.java) { runBlocking { repository.sync(set) } }
            assertThrows(IOException::class.java) { runBlocking { repository.remove(set.id) } }
            assertEquals(saved, application.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("sets", null))
            assertTrue(endpoint.operations.isEmpty())
            assertEquals(0, documents.queries)
            assertFalse(repository.busy.value)
        } finally {
            foreignOwner.close()
        }
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
    }

    @Test fun emptyRepositoryDoesNotAcquireEvenWhenFactoryWouldFail() {
        var created = 0
        val unavailable = SyncOperationLeaseFactory { created++; throw IOException("Unavailable fixture") }
        val repository = SyncRepository(application, operationLeases = unavailable)
        assertEquals(SyncReport(), runBlocking { repository.syncAll() })
        assertEquals(0, created)
        val foreignOwner = SyncOperationLeaseFactory().acquire()
        try {
            assertEquals(Result.success(), runBlocking { runSyncWork(application) })
            assertTrue(endpoint.operations.isEmpty())
            assertEquals(0, documents.queries)
            val preferences = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertFalse(preferences.contains("sets"))
            assertFalse(preferences.contains("origin"))
            assertFalse(preferences.all.keys.any { it.startsWith("manifest.") })
        } finally {
            foreignOwner.close()
        }
        assertEquals(1 to 1, ShadowSyncLocalSocket.counts())
    }

    private class EmptyDocuments : ContentProvider() {
        var queries = 0
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            queries++
            return MatrixCursor(projection ?: emptyArray())
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Unexpected document insert")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected document update")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected document delete")
    }

    private class EmptyEndpoint(private val account: String) : ContentProvider() {
        val operations = mutableListOf<String>()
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
                "request" -> check(operation == "get_identity")
                "request_for_account" -> {
                    check(operation == "get_identity")
                    check(extras.getString("expected_account") == account)
                }
                "request_for_owner" -> {
                    check(extras.getString("expected_account") == account)
                    check(extras.getString("expected_provider_generation") == TEST_SYNC_PROVIDER_GENERATION)
                }
                else -> error("Unexpected IPC method: $method")
            }
            operations += operation
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", account)
                "register_app", "register_resource" -> JSONObject.NULL
                "list_groups", "log_read" -> JSONArray()
                "list_resources" -> syncFixtureResources(context!!)
                "get_resource_access" -> syncFixtureAccess(JSONObject(extras.getString("request")!!), syncFixtureResources(context!!))
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                    .put("content_hash", JSONObject.NULL).put("total_size", 0)
                else -> error("Unexpected fixture operation: $operation")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", syncFixtureResult(operation))
                    .put("data", data).put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).toString())
            }
        }
    }
}
