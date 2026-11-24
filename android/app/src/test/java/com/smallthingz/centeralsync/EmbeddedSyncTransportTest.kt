package com.smallthingz.centeralsync

import android.app.Application
import android.content.Context
import androidx.work.ListenableWorker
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

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = EmbeddedSyncTransportTest.HostApplication::class)
class EmbeddedSyncTransportTest {
    class HostApplication : Application(), SyncFeatureHost {
        internal val recording = RecordingTransport()
        override val syncProviderTransport: SyncProviderTransport = recording
    }

    internal class RecordingTransport : SyncProviderTransport {
        val requests = mutableListOf<Pair<String, String?>>()
        var account = ACCOUNT_A
        override fun request(requestJson: String, expectedAccount: String?): String {
            val operation = JSONObject(requestJson).getString("operation")
            requests += operation to expectedAccount
            if (expectedAccount != null && expectedAccount != account) {
                return JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "account_changed").put("message", "The current account changed")).toString()
            }
            val data = if (operation == "get_identity") JSONObject().put("public_key", account) else JSONObject()
            return JSONObject().put("result", "applied").put("data", data).toString()
        }
    }

    private val application: HostApplication get() = RuntimeEnvironment.getApplication() as HostApplication

    @Before fun reset() {
        application.recording.requests.clear()
        application.recording.account = ACCOUNT_A
        application.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
    }

    @Test fun hostApplicationSuppliesTransportWithoutAnActivityOrExternalProvider() {
        assertTrue(ProviderAccess.read(application).allowed)
        val client = CenteralClient(application)
        assertEquals(ACCOUNT_A, client.currentAccount())
        client.forAccount(ACCOUNT_A).registerApp()
        assertEquals(listOf("get_identity" to null, "register_app" to ACCOUNT_A), application.recording.requests)
    }

    @Test fun scopedClientKeepsOriginalAccountWhenHostAccountChanges() {
        val scoped = CenteralClient(application).forAccount(ACCOUNT_A)
        application.recording.account = ACCOUNT_B
        val failure = assertThrows(CenteralRequestRejected::class.java) { scoped.registerApp() }
        assertEquals("account_changed", failure.code)
        assertEquals(listOf("register_app" to ACCOUNT_A), application.recording.requests)
    }

    @Test fun embeddedMutationsStillRequireExplicitAccountBeforeDispatch() {
        assertThrows(IllegalStateException::class.java) { CenteralClient(application).registerApp() }
        assertTrue(application.recording.requests.isEmpty())
    }

    @Test fun freshEmbeddedWorkerDoesNotPublishOrCreateFolderConfiguration() {
        val preferences = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertFalse(preferences.contains("sets"))
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())

        val result = runBlocking { runSyncWork(application) }

        assertEquals(ListenableWorker.Result.success(), result)
        assertTrue(application.recording.requests.isEmpty())
        assertTrue(SyncRepository(application).sets().isEmpty())
        assertFalse(preferences.contains("sets"))
        assertFalse(preferences.contains("origin"))
        assertFalse(preferences.all.keys.any { it.startsWith("manifest.") })
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
    }

    @Test fun freshWorkerResolvesApplicationTransportWithoutActivityInitialization() {
        val saved = JSONArray().put(JSONObject()
            .put("id", "1234567890abcdef1234567890abcdef")
            .put("name", "Preserved other account folder")
            .put("tree_uri", "content://owned.fixture/tree/never-opened")
            .put("group_ids", JSONArray())
            .put("account_id", ACCOUNT_B)).toString()
        val preferences = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(preferences.edit().putString("sets", saved).commit())
        val result = runBlocking { runSyncWork(application) }
        assertEquals(ListenableWorker.Result.retry(), result)
        assertEquals(listOf("get_identity" to null), application.recording.requests)
        assertEquals(saved, preferences.getString("sets", null))
        assertTrue(SyncRepository(application).lastError().orEmpty().contains(ACCOUNT_B))
    }

    companion object {
        private const val ACCOUNT_A = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        private const val ACCOUNT_B = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    }
}
