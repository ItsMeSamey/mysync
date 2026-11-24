package com.smallthingz.centeralsync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

/** Ordinary Binder-shape fixtures; native pre-effect enforcement is qualified separately. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StandaloneResolverOwnerTest {
    private lateinit var endpoint: RecordingProvider
    private val context: Context get() = RuntimeEnvironment.getApplication()

    @Before fun installOwnedFixture() {
        endpoint = RecordingProvider().also {
            it.attachInfo(context, ProviderInfo().apply {
                authority = ProviderAccess.AUTHORITY
                exported = true
            })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, it)
        }
    }

    @Test fun capturesOneReadOnlyIdentityThenPinsOpaqueOwnerForEveryBoundRequest() {
        val client = CenteralClient(context.contentResolver).forAccount(ACCOUNT.uppercase())

        assertEquals(TOKEN, client.providerGeneration)
        assertEquals(1, endpoint.calls.size)
        assertCapture(endpoint.calls.single())
        assertEquals(ACCOUNT, client.currentAccount())
        client.registerApp()
        client.filePut("sync/owned/tree", "hello.txt", byteArrayOf(1, 2, 3))

        assertEquals(listOf("request_for_account", "request_for_owner", "request_for_owner", "request_for_owner"),
            endpoint.calls.map { it.method })
        endpoint.calls.drop(1).forEach { assertOwner(it, TOKEN) }
        assertEquals(listOf("register_app", "file_put"), endpoint.effects)
        assertEquals(1, endpoint.calls.count { it.method == "request_for_account" })
    }

    @Test fun replacementAfterCaptureRejectsOldEffectAndFreshBindingCanProceed() {
        val client = CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        client.registerApp()
        endpoint.replaceOwner(NEXT_TOKEN)

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            client.filePut("sync/owned/tree", "hello.txt", byteArrayOf(4))
        }

        assertEquals("provider_changed", failure.code)
        assertEquals("file_put", failure.operation)
        assertEquals("sync/owned/tree", failure.resourceId)
        assertEquals(listOf("register_app"), endpoint.effects)
        assertOwner(endpoint.calls.last(), TOKEN)
        assertEquals(1, endpoint.calls.count { it.method == "request_for_account" })
        assertEquals(TOKEN, client.providerGeneration)

        val successor = CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        successor.registerApp()

        assertEquals(NEXT_TOKEN, successor.providerGeneration)
        assertEquals(listOf("register_app", "register_app"), endpoint.effects)
        assertOwner(endpoint.calls.last(), NEXT_TOKEN)
        assertEquals(2, endpoint.calls.count { it.method == "request_for_account" })
    }

    @Test fun suppliedDiscoveredOwnerDoesNotRecaptureAndIsRejectedBeforeEffectWhenStale() {
        endpoint.replaceOwner(NEXT_TOKEN)
        val client = CenteralClient(context.contentResolver).forAccount(
            ACCOUNT, expectedProviderGeneration = TOKEN)

        assertTrue(endpoint.calls.isEmpty())
        assertEquals(TOKEN, client.providerGeneration)
        val failure = assertThrows(CenteralRequestRejected::class.java) { client.currentAccount() }

        assertEquals("provider_changed", failure.code)
        assertEquals(1, endpoint.calls.size)
        assertOwner(endpoint.calls.single(), TOKEN)
        assertTrue(endpoint.effects.isEmpty())
        assertTrue(endpoint.calls.none { it.method == "request_for_account" || it.method == "request" })
    }

    @Test fun malformedOrMissingCaptureOwnerCannotProduceAnEffect() {
        val malformed = listOf(null, JSONObject.NULL, "", " \t\n", 4, JSONObject().put("owner", TOKEN))
        malformed.forEach { value ->
            endpoint.calls.clear()
            endpoint.effects.clear()
            endpoint.captureToken = value

            val failure = assertThrows(IllegalStateException::class.java) {
                CenteralClient(context.contentResolver).forAccount(ACCOUNT)
            }

            assertUpdateRequired(failure)
            assertEquals(1, endpoint.calls.size)
            assertCapture(endpoint.calls.single())
            assertTrue(endpoint.effects.isEmpty())
        }
    }

    @Test fun nonIdentityCaptureResponseWithOtherwiseValidMetadataIsRejected() {
        endpoint.captureResult = "applied"

        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        }

        assertUpdateRequired(failure)
        assertEquals(1, endpoint.calls.size)
        assertCapture(endpoint.calls.single())
        assertTrue(endpoint.effects.isEmpty())
    }

    @Test fun captureIdentityMustMatchTheRequestedAccount() {
        endpoint.captureAccount = OTHER_ACCOUNT

        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        }

        assertTrue(failure.message.orEmpty().contains("account", ignoreCase = true))
        assertEquals(1, endpoint.calls.size)
        assertCapture(endpoint.calls.single())
        assertTrue(endpoint.effects.isEmpty())
    }

    @Test fun captureRejectionRetainsItsStructuredCodeAndDoesNotTryOwnerOrLegacyMutation() {
        endpoint.captureError = "account_changed"

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        }

        assertEquals("account_changed", failure.code)
        assertEquals("get_identity", failure.operation)
        assertEquals(1, endpoint.calls.size)
        assertCapture(endpoint.calls.single())
        assertTrue(endpoint.effects.isEmpty())
    }

    @Test fun unknownOwnerMethodRequiresProviderUpdateWithoutWeakFallback() {
        assertUnsupportedOwner(IllegalArgumentException("unknown Centeral IPC method"))
    }

    @Test fun unsupportedOwnerMethodRequiresProviderUpdateWithoutWeakFallback() {
        assertUnsupportedOwner(UnsupportedOperationException("owner requests are unsupported"))
    }

    @Test fun nullOwnerResponseRequiresProviderUpdateWithoutWeakFallback() {
        val client = CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        endpoint.ownerReturnsNull = true

        val failure = assertThrows(IllegalStateException::class.java) { client.registerApp() }

        assertUpdateRequired(failure)
        assertOnlyCaptureAndFailedOwner()
    }

    @Test fun ownerPermissionFailureRetainsTheOriginalFailureWithoutFallback() {
        val client = CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        val denied = SecurityException("Provider permission is not granted")
        endpoint.ownerFailure = denied

        val failure = assertThrows(SecurityException::class.java) { client.registerApp() }

        assertSame(denied, failure)
        assertOnlyCaptureAndFailedOwner()
    }

    @Test fun blankSuppliedOwnerDoesNotAttemptCaptureOrMutation() {
        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).forAccount(
                ACCOUNT, expectedProviderGeneration = " \t")
        }

        assertUpdateRequired(failure)
        assertTrue(endpoint.calls.isEmpty())
        assertTrue(endpoint.effects.isEmpty())
    }

    @Test fun standaloneResolverCannotSilentlyAcceptAnEmbeddedHostGeneration() {
        val failure = assertThrows(IllegalStateException::class.java) {
            CenteralClient(context.contentResolver).forAccount(ACCOUNT, expectedHostGeneration = 1L)
        }

        assertTrue(failure.message.orEmpty().contains("embedded", ignoreCase = true))
        assertTrue(endpoint.calls.isEmpty())
        assertTrue(endpoint.effects.isEmpty())
    }

    private fun assertUnsupportedOwner(cause: RuntimeException) {
        val client = CenteralClient(context.contentResolver).forAccount(ACCOUNT)
        endpoint.ownerFailure = cause

        val failure = assertThrows(IllegalStateException::class.java) { client.registerApp() }

        assertUpdateRequired(failure)
        assertSame(cause, failure.cause)
        assertOnlyCaptureAndFailedOwner()
    }

    private fun assertOnlyCaptureAndFailedOwner() {
        assertEquals(2, endpoint.calls.size)
        assertCapture(endpoint.calls.first())
        assertOwner(endpoint.calls.last(), TOKEN)
        assertEquals("register_app", endpoint.calls.last().operation)
        assertTrue(endpoint.effects.isEmpty())
        assertTrue(endpoint.calls.none { it.method == "request" })
    }

    private fun assertUpdateRequired(failure: Throwable) {
        val message = failure.message.orEmpty()
        assertTrue(message, message.contains("update", ignoreCase = true))
        assertTrue(message, message.contains(BuildConfig.CENTERAL_PROVIDER_NAME))
        assertTrue(message, message.contains("retry", ignoreCase = true))
    }

    private fun assertCapture(call: Call) {
        assertEquals("request_for_account", call.method)
        assertEquals("get_identity", call.operation)
        assertEquals(setOf("app_id", "request", "expected_account"), call.extras.keySet())
        assertEquals(CenteralClient.APP_ID, call.extras.getString("app_id"))
        assertEquals(ACCOUNT, call.extras.getString("expected_account"))
    }

    private fun assertOwner(call: Call, generation: String) {
        assertEquals("request_for_owner", call.method)
        assertEquals(setOf("app_id", "request", "expected_account", "expected_provider_generation"), call.extras.keySet())
        assertEquals(CenteralClient.APP_ID, call.extras.getString("app_id"))
        assertEquals(ACCOUNT, call.extras.getString("expected_account"))
        assertEquals(generation, call.extras.getString("expected_provider_generation"))
    }

    private data class Call(val method: String, val extras: Bundle) {
        val operation = JSONObject(checkNotNull(extras.getString("request"))).getString("operation")
    }

    private class RecordingProvider : ContentProvider() {
        val calls = mutableListOf<Call>()
        val effects = mutableListOf<String>()
        var generation = TOKEN
        var captureToken: Any? = TOKEN
        var captureAccount = ACCOUNT
        var captureResult = "identity"
        var captureError: String? = null
        var ownerFailure: RuntimeException? = null
        var ownerReturnsNull = false

        fun replaceOwner(next: String) {
            generation = next
            captureToken = next
        }

        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Unexpected Provider insert")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected Provider update")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected Provider delete")

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
            val call = Call(method, Bundle(checkNotNull(extras)))
            calls += call
            return when (method) {
                "request_for_account" -> {
                    check(call.operation == "get_identity") { "Only read-only account capture is allowed" }
                    check(call.extras.getString("expected_account") == ACCOUNT)
                    captureError?.let { return response(rejection(it)) }
                    response(identity(captureAccount, captureToken, captureResult))
                }
                "request_for_owner" -> {
                    ownerFailure?.let { throw it }
                    if (ownerReturnsNull) return null
                    if (call.extras.getString("expected_account") != ACCOUNT) return response(rejection("account_changed"))
                    if (call.extras.getString("expected_provider_generation") != generation) {
                        return response(rejection("provider_changed"))
                    }
                    when (call.operation) {
                        "get_identity" -> response(identity(ACCOUNT, generation, "identity"))
                        "register_app", "file_put" -> {
                            // This records an ordinary fixture effect only after exact owner admission.
                            effects += call.operation
                            response(JSONObject().put("result", "applied").put("data", JSONObject.NULL))
                        }
                        else -> error("Unexpected owned operation: " + call.operation)
                    }
                }
                else -> error("Unexpected weak fallback method: " + method)
            }
        }

        private fun response(json: JSONObject) = Bundle().apply { putString("response", json.toString()) }
        private fun identity(account: String, token: Any?, result: String) = JSONObject()
            .put("result", result)
            .put("data", JSONObject().put("public_key", account))
            .also { if (token != null) it.put("provider_generation", token) }
        private fun rejection(code: String) = JSONObject().put("result", "error")
            .put("data", JSONObject().put("code", code).put("message", "Provider rejected " + code))
    }

    private companion object {
        const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        const val OTHER_ACCOUNT = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        const val TOKEN = " Opaque:Native/Owner-AbC=1 "
        const val NEXT_TOKEN = "Opaque:Native/Owner-dEf=2"
    }
}
