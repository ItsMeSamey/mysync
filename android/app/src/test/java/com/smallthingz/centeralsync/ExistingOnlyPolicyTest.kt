package com.smallthingz.centeralsync

import android.app.Application
import android.content.Context
import android.net.Uri
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Real client/repository policy with an owned fake transport, not native approval authority. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class ExistingOnlyPolicyTest {
    private val account = "a".repeat(64)
    private val app = "browser.example"
    private val setId = "b".repeat(32)
    private val tree = Uri.parse("content://owned.documents/tree/owned")

    private inner class Transport : SyncProviderTransport {
        val operations = mutableListOf<String>()
        val admissions = mutableListOf<Triple<String, Long?, String?>>()
        var records = bundle()
        var rejectWrites = false
        override val providerGeneration = "c".repeat(64)
        override fun forAccount(accountId: String, expectedHostGeneration: Long?, expectedProviderGeneration: String?): SyncProviderTransport {
            assertEquals(account, accountId)
            admissions += Triple(accountId, expectedHostGeneration, expectedProviderGeneration)
            return this
        }
        override fun request(requestJson: String, expectedAccount: String?): String {
            val request = JSONObject(requestJson)
            val operation = request.getString("operation")
            operations += operation
            check(expectedAccount == account || operation == "get_identity")
            return when (operation) {
                "get_identity" -> JSONObject().put("data", JSONObject().put("public_key", account)).toString()
                "list_resources" -> JSONObject().put("data", records).toString()
                "get_resource_access" -> {
                    val id = request.getString("resource_id")
                    val row = (0 until records.length()).map(records::getJSONObject)
                        .single { it.getJSONObject("key").getString("resource_id") == id }
                    assertEquals(row.getString("public_key"), request.getString("expected_public_key"))
                    JSONObject().put("result", "resource_access").put("data", JSONObject()
                        .put("key", row.getJSONObject("key")).put("public_key", row.getString("public_key"))
                        .put("can_read", true).put("can_write", true)).toString()
                }
                "file_put", "log_append" -> if (rejectWrites) JSONObject().put("result", "error")
                    .put("data", JSONObject().put("code", "permission_denied").put("message", "Owned grant denied")).toString()
                    else error("This fixture never pretends a write succeeded")
                else -> error("Unexpected transport effect: $operation")
            }
        }
    }
    private fun bundle(): JSONArray = JSONArray().apply {
        syncResourceKinds(setId).entries.forEachIndexed { index, (id, kind) ->
            put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", id))
                .put("display_name", "Owned folder").put("kind", kind)
                .put("public_key", index.toString(16).padStart(64, '0'))
                .put("metadata", JSONObject().put("centeralsync.set_id", setId)
                    .put("centeralsync.name", "Owned folder").put("centeralsync.alpha", "true")))
        }
    }
    private class Grants : FolderGrantAccess {
        var takes = 0
        var releases = 0
        override fun persisted() = emptyList<Pair<Uri, Int>>()
        override fun take(uri: Uri, modes: Int) { takes++ }
        override fun release(uri: Uri, modes: Int) { releases++ }
    }
    private fun repository(transport: Transport, grants: Grants = Grants()): SyncRepository {
        val context = RuntimeEnvironment.getApplication()
        check(context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit())
        return SyncRepository(context, folderGrants = grants,
            accountClient = CenteralClient.existingBundle(transport, app),
            operationLeases = SyncOperationLeaseFactory { object : SyncLeaseSocket {
                override fun bind() = Unit
                override fun close() = Unit
            } })
    }

    @Test fun accountBindingKeepsPolicyAndDeniedOperationsNeverReachTransport() {
        val transport = Transport()
        val initial = CenteralClient.existingBundle(transport, app)
        assertEquals(account, initial.currentAccount())
        val client = initial.forAccount(account, 12L, transport.providerGeneration)
        assertEquals(Triple(account, 12L, transport.providerGeneration), transport.admissions.single())
        val before = transport.operations.toList()
        assertThrows(IllegalStateException::class.java) { client.registerApp() }
        assertThrows(IllegalStateException::class.java) { client.registerResource("new", "New", "hyperdrive", JSONObject()) }
        assertThrows(IllegalStateException::class.java) { client.groups() }
        assertThrows(IllegalStateException::class.java) { client.share("group", "sync/$setId/files", true) }
        for (operation in listOf("register_app", "register_resource", "unregister_resource", "share_resource",
            "unshare_resource", "list_groups", "create_group", "kv_put", "open_session")) {
            assertThrows(IllegalStateException::class.java) { client.request(JSONObject().put("operation", operation)) }
        }
        assertEquals(before, transport.operations)
        assertEquals(3, client.listResources().length())
        // Being on the local allowlist never fabricates a successful Provider response.
        transport.rejectWrites = true
        val failure = assertThrows(CenteralRequestRejected::class.java) {
            client.request(JSONObject().put("operation", "file_put").put("resource_id", "sync/$setId/files"))
        }
        assertEquals("permission_denied", failure.code)
        assertEquals("Owned grant denied", failure.message)
    }

    @Test fun bothRealDiscoveryPathsReadExistingBundleWithoutRegistrationOrGroups() = runBlocking {
        val transport = Transport()
        val repository = repository(transport)
        val nativeShape = repository.discover()
        assertEquals(account, nativeShape.accountId)
        assertTrue(nativeShape.groups.isEmpty())
        assertEquals(setId, nativeShape.available.single().id)
        val applicationShape = repository.discoverApplication()
        assertEquals(account, applicationShape.accountId)
        assertTrue(applicationShape.groups.isEmpty())
        assertEquals(2, transport.operations.count { it == "list_resources" })
        assertEquals(6, transport.operations.count { it == "get_resource_access" })
        assertTrue(transport.operations.all { it in setOf("get_identity", "list_resources", "get_resource_access") })
        assertTrue(repository.sets().isEmpty())
        assertFalse(repository.busy.value)
    }

    @Test fun missingBundleCannotBeCreatedEvenWithCreationPendingAndWritableExistingResources() {
        val transport = Transport()
        val client = CenteralClient.existingBundle(transport, app).forAccount(account)
        val set = SyncSet(setId, "Owned folder", tree.toString(), emptySet(), accountId = account,
            mode = SyncMode.SendReceive, resourceCreationPending = true)
        assertEquals(3, ensureSyncBundle(set, client.syncBundleGateway()).size)
        transport.records.remove(2)
        transport.operations.clear()
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(set, client.syncBundleGateway()) }
        assertEquals(listOf("list_resources", "get_resource_access", "get_resource_access"), transport.operations)
        assertEquals(2, transport.records.length())
        transport.records = JSONArray()
        transport.operations.clear()
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(set, client.syncBundleGateway()) }
        assertEquals(listOf("list_resources"), transport.operations)
    }

    @Test fun newSpaceAndGrantConfigurationFailBeforeLocalAttachmentOrGrantAcquisition() {
        val transport = Transport()
        val grants = Grants()
        val repository = repository(transport, grants)
        assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.add(tree, "New space", emptySet(), accountId = account) }
        }
        assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.add(tree, "Owned folder", setOf("group"),
                AvailableSet(setId, "Owned folder", account, true), accountId = account) }
        }
        val expected = SyncSet(setId, "Owned folder", tree.toString(), emptySet(), accountId = account)
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.reviewSharing(expected, "group") } }
        assertTrue(repository.sets().isEmpty())
        assertEquals(0, grants.takes)
        assertEquals(0, grants.releases)
        assertTrue(transport.operations.all { it == "get_identity" })
        assertFalse(repository.busy.value)
    }
}
