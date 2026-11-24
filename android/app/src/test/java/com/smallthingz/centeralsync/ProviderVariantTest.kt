package com.smallthingz.centeralsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.pm.PackageManager
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ProviderVariantTest {
    private val qa = BuildConfig.BUILD_TYPE == "qa"
    private val expectedAppId = if (qa) "com.smallthingz.centeralsync.qa" else "com.smallthingz.centeralsync"
    private val expectedProvider = if (qa) "com.smallthingz.centeral.qa" else "com.smallthingz.centeral"
    private val otherProvider = if (qa) "com.smallthingz.centeral" else "com.smallthingz.centeral.qa"
    private val expectedLabel = if (qa) "CenteralSync QA" else "CenteralSync"
    private val expectedProviderName = if (qa) "Centeral QA" else "Centeral"
    private val context: Application get() = RuntimeEnvironment.getApplication()

    @Test fun compiledIdentityAndMergedManifestUseTheSelectedFamily() {
        assertEquals(expectedAppId, context.packageName)
        assertEquals(expectedAppId, BuildConfig.APPLICATION_ID)
        assertEquals(expectedAppId, CenteralClient.APP_ID)
        assertEquals(expectedProvider, ProviderAccess.PACKAGE)
        assertEquals("$expectedProvider.ipc", ProviderAccess.AUTHORITY)
        assertEquals("$expectedProvider.permission.USE_PROVIDER", ProviderAccess.PERMISSION)
        assertEquals(expectedProviderName, BuildConfig.CENTERAL_PROVIDER_NAME)
        assertEquals(expectedLabel, BuildConfig.APP_DISPLAY_NAME)
        assertEquals(expectedLabel, context.applicationInfo.loadLabel(context.packageManager).toString())
        val manifest = context.packageManager.getPackageInfo(context.packageName, PackageManager.GET_PERMISSIONS)
        val requested = manifest.requestedPermissions.orEmpty().toSet()
        assertTrue(requested.contains("$expectedProvider.permission.USE_PROVIDER"))
        assertFalse(requested.contains("$otherProvider.permission.USE_PROVIDER"))
        assertEquals(
            "Install $expectedProviderName on this device, then open it and sign in. Return here and tap Retry.",
            ProviderAccessState(false, false).explanation,
        )
    }

    @Test fun readinessRequiresTheSelectedProviderAndItsOrdinaryPermission() {
        installProvider(otherProvider)
        shadowOf(context).grantPermissions("$expectedProvider.permission.USE_PROVIDER")
        assertFalse(ProviderAccess.read(context).installed)
        assertFalse(ProviderAccess.read(context).allowed)

        installProvider(expectedProvider)
        shadowOf(context).denyPermissions("$expectedProvider.permission.USE_PROVIDER")
        shadowOf(context).grantPermissions("$otherProvider.permission.USE_PROVIDER")
        assertTrue(ProviderAccess.read(context).installed)
        assertFalse(ProviderAccess.read(context).allowed)

        shadowOf(context).grantPermissions("$expectedProvider.permission.USE_PROVIDER")
        assertTrue(ProviderAccess.read(context).allowed)
    }

    @Test fun resolverUsesTheSelectedProviderAndSendsTheActualAppIdentity() {
        val selected = installProvider(expectedProvider)
        val other = installProvider(otherProvider)
        val client = CenteralClient(context.contentResolver)
        assertEquals(ACCOUNT, client.currentAccount())
        client.forAccount(ACCOUNT).registerApp()

        assertEquals(listOf(expectedAppId, expectedAppId, expectedAppId), selected.appIds)
        assertEquals(listOf("request", "request_for_account", "request_for_owner"), selected.methods)
        assertEquals(listOf(null, ACCOUNT, ACCOUNT), selected.expectedAccounts)
        assertEquals(listOf(null, null, TEST_SYNC_PROVIDER_GENERATION), selected.expectedGenerations)
        assertEquals(expectedLabel, selected.registeredName)
        assertEquals(0, other.appIds.size)
    }

    @Test fun resolverDoesNotFallBackToTheOtherFamilyWhenTheSelectedProviderIsAbsent() {
        val other = installProvider(otherProvider)
        val failure = runCatching { CenteralClient(context.contentResolver).currentAccount() }.exceptionOrNull()
        assertNotNull("A missing selected Provider must fail without trying another family", failure)
        assertTrue(other.appIds.isEmpty())
    }

    @Test fun invalidProviderIdentityNamesTheSelectedAppToOpen() {
        val selected = installProvider(expectedProvider).apply { identity = "not-an-account" }
        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).currentAccount()
        }
        assertEquals(
            "Centeral did not provide a valid account identity. Open $expectedProviderName and retry.",
            failure.message,
        )
        assertEquals(listOf("request"), selected.methods)
        assertEquals(listOf(expectedAppId), selected.appIds)
    }

    @Test fun unsupportedBoundRequestNamesTheSelectedAppToUpdate() {
        val selected = installProvider(expectedProvider).apply { rejectBoundRequests = true }
        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).forAccount(ACCOUNT).registerApp()
        }
        assertEquals(
            "Update $expectedProviderName, then retry. This version cannot verify the sync account.",
            failure.message,
        )
        assertTrue(failure.cause is IllegalArgumentException)
        assertEquals("Account-bound test requests are unsupported", failure.cause?.message)
        assertEquals(listOf("request_for_account"), selected.methods)
        assertEquals(listOf(ACCOUNT), selected.expectedAccounts)
        assertEquals(listOf(expectedAppId), selected.appIds)
        assertNull(selected.registeredName)
    }

    private fun installProvider(packageName: String): RecordingProvider {
        val info = ProviderInfo().apply {
            authority = "$packageName.ipc"
            this.packageName = packageName
            name = "$packageName.TestProvider"
            exported = true
            readPermission = "$packageName.permission.USE_PROVIDER"
        }
        shadowOf(context.packageManager).addOrUpdateProvider(info)
        return RecordingProvider().also {
            it.attachInfo(context, info)
            ShadowContentResolver.registerProviderInternal(info.authority, it)
        }
    }

    private class RecordingProvider : ContentProvider() {
        val appIds = mutableListOf<String?>()
        val methods = mutableListOf<String>()
        val expectedAccounts = mutableListOf<String?>()
        val expectedGenerations = mutableListOf<String?>()
        var registeredName: String? = null
        var identity: String = ACCOUNT
        var rejectBoundRequests = false

        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = JSONObject(requireNotNull(extras).getString("request")!!)
            appIds += extras.getString("app_id")
            methods += method
            expectedAccounts += extras.getString("expected_account")
            expectedGenerations += extras.getString("expected_provider_generation")
            assertEquals(CenteralClient.APP_ID, extras.getString("app_id"))
            val operation = request.getString("operation")
            when (method) {
                "request" -> {
                    assertEquals("get_identity", operation)
                    assertNull(extras.getString("expected_account"))
                    assertNull(extras.getString("expected_provider_generation"))
                }
                "request_for_account" -> {
                    assertEquals("get_identity", operation)
                    assertEquals(ACCOUNT, extras.getString("expected_account"))
                    assertNull(extras.getString("expected_provider_generation"))
                }
                "request_for_owner" -> {
                    assertEquals(ACCOUNT, extras.getString("expected_account"))
                    assertEquals(TEST_SYNC_PROVIDER_GENERATION, extras.getString("expected_provider_generation"))
                }
                else -> error("Unexpected test IPC method: $method")
            }
            if (rejectBoundRequests && method == "request_for_account") {
                throw IllegalArgumentException("Account-bound test requests are unsupported")
            }
            val data = when (operation) {
                "get_identity" -> JSONObject().put("public_key", identity)
                "register_app" -> {
                    registeredName = request.getString("display_name")
                    JSONObject()
                }
                else -> error("Unexpected test request")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", if (operation == "get_identity") "identity" else "ok")
                    .put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).put("data", data).toString())
            }
        }
    }

    companion object {
        private const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    }
}

