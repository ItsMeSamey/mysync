package com.smallthingz.centeralsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.SharedPreferences
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import kotlinx.coroutines.CancellationException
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
@Config(sdk = [35], application = Application::class)
class MixedFolderDiscoveryTest {
    private lateinit var context: Context
    private lateinit var prefs: SharedPreferences
    private lateinit var provider: MixedFolderProvider
    private lateinit var repository: SyncRepository
    private lateinit var savedFolder: String

    @Before fun prepare() {
        context = RuntimeEnvironment.getApplication()
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        savedFolder = JSONArray().put(JSONObject()
            .put("id", ATTACHED_ID).put("name", "Own saved folder")
            .put("tree_uri", "content://fixture.documents/tree/root")
            .put("group_ids", JSONArray()).put("last_sync_ms", 12345L)
            .put("account_id", TEST_SYNC_ACCOUNT)).toString()
        assertTrue(prefs.edit().clear().putString("sets", savedFolder).commit())
        provider = MixedFolderProvider()
        provider.attachInfo(context, ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            exported = true
        })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, provider)
        repository = SyncRepository(context)
    }

    @Test fun pendingReviewOmitsOnlyItsFolderAndRetryRechecksEveryMember() {
        for (member in syncResourceKinds(REVIEW_ID).keys) {
            provider.reviewResource = member
            provider.requests.clear()
            assertTrue(prefs.edit().putString(DISCOVERY_ERROR_KEY, "Previous discovery failure")
                .putString("last_error", "Previous local folder failure").commit())

            val found = runBlocking { repository.discover() }

            assertEquals(TEST_SYNC_ACCOUNT, found.accountId)
            assertEquals(TEST_SYNC_PROVIDER_GENERATION, found.providerGeneration)
            assertEquals(listOf(Group("g", "Group")), found.groups)
            assertEquals(readableFolders(), found.available)
            assertFalse(found.available.any { it.id == REVIEW_ID || it.id == ATTACHED_ID })
            assertEquals(savedFolder, prefs.getString("sets", null))
            assertNull(prefs.getString(DISCOVERY_ERROR_KEY, null))
            assertEquals("Previous local folder failure", repository.lastError())
            assertFalse(repository.busy.value)
            val checked = provider.requests.filter { it.getString("operation") == "get_resource_access" }
                .map { it.getString("resource_id") }
            assertTrue(checked.contains(member))
            assertTrue(checked.containsAll(syncResourceKinds(READ_ONLY_ID).keys))
            assertTrue(checked.containsAll(syncResourceKinds(WRITABLE_ID).keys))
            assertFalse(checked.any { it in syncResourceKinds(ATTACHED_ID).keys })

            provider.reviewResource = null
            provider.requests.clear()
            repository = SyncRepository(context)
            val retried = runBlocking { repository.discover() }

            assertEquals(listOf(
                readableFolders()[0],
                AvailableSet(REVIEW_ID, "Needs review", TEST_SYNC_ACCOUNT, canWrite = true),
                readableFolders()[1],
            ), retried.available)
            assertTrue(provider.requests.filter { it.getString("operation") == "get_resource_access" }
                .map { it.getString("resource_id") }.containsAll(syncResourceKinds(REVIEW_ID).keys))
            assertEquals(savedFolder, prefs.getString("sets", null))
            assertNull(prefs.getString(DISCOVERY_ERROR_KEY, null))
            assertEquals("Previous local folder failure", repository.lastError())
        }
    }

    @Test fun unreadableReplyStillOmitsItsFolder() {
        provider.unreadableResource = syncResourceKinds(REVIEW_ID).keys.last()

        val found = runBlocking { repository.discover() }

        assertEquals(TEST_SYNC_ACCOUNT, found.accountId)
        assertEquals(readableFolders(), found.available)
        assertNull(repository.lastError())
        assertEquals(savedFolder, prefs.getString("sets", null))
    }

    @Test fun laterUnexpectedLookupFailureRemainsVisibleAfterExpectedReview() {
        provider.reviewResource = syncResourceKinds(REVIEW_ID).keys.first()
        provider.failureResource = syncResourceKinds(WRITABLE_ID).keys.first()
        for (failure in listOf(IllegalStateException("Provider is unavailable"),
            SecurityException("Cannot read this Provider status"))) {
            provider.lookupFailure = failure

            val thrown = assertThrows(failure.javaClass) { runBlocking { repository.discover() } }

            assertEquals(failure.javaClass, thrown.javaClass)
            assertEquals(failure.message, thrown.message)
            assertEquals(failure.message, repository.lastError())
            assertEquals(savedFolder, prefs.getString("sets", null))
            assertFalse(repository.busy.value)
        }
    }

    @Test fun reviewTextOnCatalogFailureRemainsVisible() {
        provider.catalogFailure = SecurityException(REVIEW_MESSAGE)

        val thrown = assertThrows(SecurityException::class.java) { runBlocking { repository.discover() } }

        assertEquals(SecurityException::class.java, thrown.javaClass)
        assertEquals(REVIEW_MESSAGE, thrown.message)
        assertEquals(REVIEW_MESSAGE, repository.lastError())
        assertFalse(repository.busy.value)
    }

    @Test fun changedProviderReplyRemainsVisibleAfterExpectedReview() {
        provider.reviewResource = syncResourceKinds(REVIEW_ID).keys.first()
        provider.changedProviderResource = syncResourceKinds(WRITABLE_ID).keys.first()

        val thrown = assertThrows(CenteralRequestRejected::class.java) { runBlocking { repository.discover() } }

        assertEquals("provider_changed", thrown.code)
        assertEquals("get_resource_access", thrown.operation)
        assertEquals(provider.changedProviderResource, thrown.resourceId)
        assertEquals("The Provider session changed. Refresh and retry.", repository.lastError())
        assertFalse(repository.busy.value)
    }

    @Test fun cancellationAfterExpectedReviewPreservesPriorDiscoveryError() {
        provider.reviewResource = syncResourceKinds(REVIEW_ID).keys.first()
        provider.failureResource = syncResourceKinds(WRITABLE_ID).keys.first()
        provider.lookupFailure = CancellationException("Cancelled discovery")
        assertTrue(prefs.edit().putString(DISCOVERY_ERROR_KEY, "Previous discovery failure").commit())

        assertThrows(CancellationException::class.java) { runBlocking { repository.discover() } }

        assertEquals("Previous discovery failure", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals(savedFolder, prefs.getString("sets", null))
        assertFalse(repository.busy.value)
    }

    private fun readableFolders() = listOf(
        AvailableSet(READ_ONLY_ID, "Readable before review", TEST_SYNC_ACCOUNT, canWrite = false),
        AvailableSet(WRITABLE_ID, "Readable after review", TEST_SYNC_ACCOUNT, canWrite = true),
    )

    private class MixedFolderProvider : ContentProvider() {
        var reviewResource: String? = null
        var unreadableResource: String? = null
        var failureResource: String? = null
        var lookupFailure: RuntimeException? = null
        var catalogFailure: SecurityException? = null
        var changedProviderResource: String? = null
        val requests = mutableListOf<JSONObject>()

        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val input = checkNotNull(extras)
            check(input.getString("app_id") == CenteralClient.APP_ID)
            val request = JSONObject(checkNotNull(input.getString("request")))
            val operation = request.getString("operation")
            when (method) {
                "request" -> check(operation == "get_identity" && input.getString("expected_account") == null)
                "request_for_account" -> check(operation == "get_identity" && input.getString("expected_account") == TEST_SYNC_ACCOUNT)
                "request_for_owner" -> check(input.getString("expected_account") == TEST_SYNC_ACCOUNT &&
                    input.getString("expected_provider_generation") == TEST_SYNC_PROVIDER_GENERATION)
                else -> error("Unexpected fixture call $method")
            }
            requests += request
            val resources = syncFixtureResources(checkNotNull(context), linkedMapOf(
                ATTACHED_ID to "Own saved folder",
                READ_ONLY_ID to "Readable before review", REVIEW_ID to "Needs review",
                WRITABLE_ID to "Readable after review",
            ))
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", TEST_SYNC_ACCOUNT)
                "register_app" -> JSONObject.NULL
                "list_groups" -> JSONArray().put(JSONObject().put("id", "g").put("name", "Group"))
                "list_resources" -> {
                    catalogFailure?.let { throw it }
                    resources
                }
                "get_resource_access" -> {
                    val id = request.getString("resource_id")
                    if (id == reviewResource) throw SecurityException(REVIEW_MESSAGE)
                    if (id == failureResource) lookupFailure?.let { throw it }
                    if (id == changedProviderResource) return response(JSONObject().put("result", "error")
                        .put("data", JSONObject().put("code", "provider_changed")
                            .put("message", "The Provider session changed. Refresh and retry.")))
                    syncFixtureAccess(request, resources, canWrite = id !in syncResourceKinds(READ_ONLY_ID).keys)
                        .apply { if (id == unreadableResource) put("can_read", false) }
                }
                else -> error("Unexpected discovery operation $operation")
            }
            return response(JSONObject().put("result", syncFixtureResult(operation))
                .put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).put("data", data))
        }

        private fun response(value: JSONObject) = Bundle().apply { putString("response", value.toString()) }
    }

    private companion object {
        val ATTACHED_ID = "a".repeat(32)
        val READ_ONLY_ID = "b".repeat(32)
        val REVIEW_ID = "c".repeat(32)
        val WRITABLE_ID = "d".repeat(32)
        const val REVIEW_MESSAGE = "This operation is outside the app's approved permissions."
    }
}
