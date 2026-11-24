package com.smallthingz.centeralssh

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.pm.PackageManager
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

/** Run in debug, release and qa: expectations are independent of the configured routing values. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class VariantProviderBindingTest {
    private data class Family(val appId: String, val provider: String, val appName: String, val providerName: String) {
        val authority get() = "$provider.ipc"
        val permission get() = "$provider.permission.USE_PROVIDER"
    }

    private val canonical = Family("com.smallthingz.centeralssh", "com.smallthingz.centeral", "CenteralSSH", "Centeral")
    private val qa = Family("com.smallthingz.centeralssh.qa", "com.smallthingz.centeral.qa", "CenteralSSH QA", "Centeral QA")
    private val expected get() = when (BuildConfig.BUILD_TYPE) {
        "debug", "release" -> canonical
        "qa" -> qa
        else -> error("Unqualified app variant: " + BuildConfig.BUILD_TYPE)
    }
    private val other get() = if (expected == qa) canonical else qa

    @Test fun generatedIdentityAndMergedManifestSelectTheSameFamily() {
        val context = RuntimeEnvironment.getApplication()
        assertEquals(expected.appId, BuildConfig.APPLICATION_ID)
        assertEquals(expected.appId, CenteralClient.APP_ID)
        assertEquals(expected.appId, context.packageName)
        assertEquals(expected.provider, BuildConfig.CENTERAL_PROVIDER_PACKAGE)
        assertEquals(expected.providerName, BuildConfig.CENTERAL_PROVIDER_NAME)
        assertEquals(expected.appName, BuildConfig.APP_DISPLAY_NAME)
        assertEquals(expected.permission, CenteralAccess.PERMISSION)
        val info = context.packageManager.getPackageInfo(context.packageName,
            PackageManager.GET_PERMISSIONS or PackageManager.GET_ACTIVITIES)
        assertEquals(expected.appName, context.packageManager.getApplicationLabel(info.applicationInfo!!).toString())
        val permissions = info.requestedPermissions.orEmpty().toSet()
        assertTrue(permissions.contains(expected.permission))
        assertFalse(permissions.contains(other.permission))
        val activities = info.activities.orEmpty().map { it.name }
        assertTrue(activities.contains("com.smallthingz.centeralssh.MainActivity"))
        if (BuildConfig.BUILD_TYPE == "qa") {
            assertFalse(activities.any { it.endsWith(".DebugCommandActivity") })
        }
    }

    @Test fun readinessRequiresTheConfiguredProviderAndItsPermission() {
        val context = RuntimeEnvironment.getApplication()
        val packages = shadowOf(context.packageManager)
        fun providerInfo(family: Family) = ProviderInfo().apply {
            authority = family.authority
            packageName = family.provider
            name = family.provider + ".FixtureProvider"
            exported = true
        }
        packages.addOrUpdateProvider(providerInfo(other))
        shadowOf(context).grantPermissions(other.permission)
        assertFalse(CenteralAccess.isAvailable(context))
        assertFalse(CenteralAccess.isGranted(context))
        assertFalse(CenteralAccess.isReady(context))
        packages.addOrUpdateProvider(providerInfo(expected))
        assertTrue(CenteralAccess.isAvailable(context))
        assertFalse(CenteralAccess.isReady(context))
        shadowOf(context).grantPermissions(expected.permission)
        assertTrue(CenteralAccess.isReady(context))
    }

    @Test fun productionResolverSendsTheActualAppIdentityOnlyToTheConfiguredProvider() {
        val context = RuntimeEnvironment.getApplication()
        val selected = register(context, expected)
        val unrelated = register(context, other)
        assertEquals(ShellOwner(account, device), CenteralClient(context.contentResolver).captureOwner())
        assertEquals(listOf("get_identity", "get_identity", "register_app", "list_devices"), selected.calls.map { it.operation })
        assertTrue(selected.calls.all { it.appId == expected.appId })
        assertEquals("request", selected.calls.first().method)
        assertNull(selected.calls.first().account)
        assertTrue(selected.calls.drop(1).all { it.method == "request_for_account" && it.account == account })
        assertEquals(expected.appName, selected.calls.single { it.operation == "register_app" }.displayName)
        assertTrue(unrelated.calls.isEmpty())
        assertTrue(selected.calls.all { it.providerGeneration == null })

        selected.calls.clear()
        assertTrue(CenteralClient(context.contentResolver).discover().isEmpty())
        assertEquals(listOf("get_identity", "register_app", "list_devices", "list_resources"),
            selected.calls.map { it.operation })
        assertTrue(selected.calls.all { it.appId == expected.appId })
        assertEquals("request", selected.calls.first().method)
        assertNull(selected.calls.first().account)
        assertNull(selected.calls.first().providerGeneration)
        assertTrue(selected.calls.drop(1).all {
            it.method == "request_for_owner" && it.account == account && it.providerGeneration == providerGeneration
        })
        assertEquals(expected.appName, selected.calls.single { it.operation == "register_app" }.displayName)
        assertTrue(unrelated.calls.isEmpty())
    }

    @Test fun selectedProviderFailureDoesNotFallBackToTheOtherInstalledFamily() {
        val context = RuntimeEnvironment.getApplication()
        val selected = register(context, expected).apply { fail = true }
        val unrelated = register(context, other)
        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).captureOwner()
        }
        assertEquals("Selected fixture unavailable", failure.message)
        assertEquals(1, selected.calls.size)
        assertTrue(unrelated.calls.isEmpty())
    }

    @Test fun actionableCompatibilityErrorsNameTheConfiguredProvider() {
        val scopedMessage = "Update " + expected.providerName + " to support account-scoped requests, then retry"
        for (throwsUnknownMethod in listOf(false, true)) {
            val client = CenteralClient { method, _, _, expectedGeneration ->
                assertNull(expectedGeneration)
                if (method == "request") {
                    JSONObject().put("result", "ok")
                        .put("data", JSONObject().put("public_key", account)).toString()
                } else if (throwsUnknownMethod) {
                    throw IllegalArgumentException("unknown Centeral IPC method")
                } else null
            }
            val failure = assertThrows(IllegalStateException::class.java) { client.captureOwner() }
            assertEquals(scopedMessage, failure.message)
        }

        val operations = mutableListOf<String>()
        val client = CenteralClient { method, request, expectedAccount, expectedGeneration ->
            assertEquals("request_for_owner", method)
            assertEquals(account, expectedAccount)
            assertEquals(providerGeneration, expectedGeneration)
            val operation = JSONObject(request).getString("operation")
            operations += operation
            when (operation) {
                "register_app" -> JSONObject().put("result", "ok").put("data", JSONObject())
                "get_stream_control_version" -> JSONObject().put("result", "stream_control_version")
                    .put("data", JSONObject().put("version", 0))
                else -> error("Unexpected operation: $operation")
            }.put("provider_generation", providerGeneration).toString()
        }
        val host = HostRecord("service", "Shell", "c".repeat(64), "d".repeat(64), "Linux", "tunnel", account,
            providerGeneration = providerGeneration)
        val failure = assertThrows(IllegalStateException::class.java) { client.open(host) }
        assertEquals("Update " + expected.providerName + " to support controlled shell cleanup", failure.message)
        assertEquals(listOf("register_app", "get_stream_control_version"), operations)
    }

    private fun register(context: Context, family: Family) = RecordingProvider().also { provider ->
        provider.attachInfo(context, ProviderInfo().apply {
            authority = family.authority
            packageName = family.provider
            name = family.provider + ".FixtureProvider"
            exported = true
        })
        ShadowContentResolver.registerProviderInternal(family.authority, provider)
    }

    private data class Call(
        val method: String,
        val appId: String?,
        val account: String?,
        val providerGeneration: String?,
        val operation: String,
        val displayName: String?,
    )
    private class RecordingProvider : ContentProvider() {
        val calls = mutableListOf<Call>()
        var fail = false
        override fun onCreate() = true
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val values = requireNotNull(extras)
            val request = JSONObject(requireNotNull(values.getString("request")))
            val operation = request.getString("operation")
            calls += Call(method, values.getString("app_id"), values.getString("expected_account"),
                values.getString("expected_provider_generation"),
                operation, if (request.has("display_name")) request.getString("display_name") else null)
            if (fail) throw IllegalStateException("Selected fixture unavailable")
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", account)
                "register_app" -> JSONObject()
                "list_devices" -> JSONArray().put(JSONObject().put("id", device).put("current", true))
                "list_resources" -> JSONArray()
                else -> error("Unexpected operation: $operation")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", "ok").put("data", data)
                    .put("provider_generation", providerGeneration).toString())
            }
        }
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun getType(uri: Uri): String? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = 0
    }

    companion object {
        private val account = "a".repeat(64)
        private val device = "b".repeat(64)
        private val providerGeneration = "e".repeat(64)
    }
}

