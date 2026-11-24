package com.smallthingz.centeral

import android.app.Application
import android.os.Bundle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/**
 * Tests the real Provider envelope parser/dispatcher with recording native callbacks.
 * No Binder identity, JNI generation comparison, or device behavior is simulated as a pass.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28], application = Application::class, manifest = Config.NONE)
class ProviderOwnerMethodTest {
    @Test
    fun unsupportedMethodRejectsBeforeBootstrapOrDispatch() {
        for (method in listOf("request_for_owner_v2", "REQUEST", "")) {
            assertRejected(method, null, "unknown Centeral IPC method")
        }
    }

    @Test
    fun requiredAppIdAndRequestRemainRequiredForEveryMethod() {
        for (method in METHODS) {
            assertRejected(method, null, "missing app_id")
            assertRejected(method, Bundle(), "missing app_id")
            assertRejected(
                method,
                Bundle().apply { putString(CenteralProvider.KEY_APP_ID, APP_ID) },
                "missing request",
            )
        }
    }

    @Test
    fun accountBoundMethodsRejectMissingAccountBeforeBootstrap() {
        for (method in listOf(
            CenteralProvider.METHOD_REQUEST_FOR_ACCOUNT,
            CenteralProvider.METHOD_REQUEST_FOR_OWNER,
        )) {
            assertRejected(method, extras(account = null), "missing expected_account")
        }
    }

    @Test
    fun ownerMethodRejectsMissingOrBlankGenerationBeforeBootstrap() {
        for (generation in listOf(null, "", " ", "\t\n", "\u2003")) {
            assertRejected(
                CenteralProvider.METHOD_REQUEST_FOR_OWNER,
                extras(generation = generation),
                "missing expected_provider_generation",
            )
        }
    }

    @Test
    fun legacyRequestIgnoresOwnerExtrasAndKeepsUnboundDispatch() {
        for (bundle in listOf(extras(account = null, generation = null), extras())) {
            val envelope = parseProviderCallEnvelope(CenteralProvider.METHOD_REQUEST, bundle)
            val probe = DispatchProbe()
            assertNull(envelope.expectedAccount)
            assertNull(envelope.expectedProviderGeneration)
            assertEquals("unbound-response", probe.execute(envelope))
            assertEquals(listOf("bootstrap", "unbound"), probe.events)
            assertEquals(listOf(NativeCall("unbound", listOf(APP_ID, REQUEST))), probe.calls)
        }
    }

    @Test
    fun legacyAccountRequestIgnoresGenerationExtrasWithoutChangingAccountValidation() {
        for (generation in listOf(null, "", " ", OPAQUE_GENERATION)) {
            // Account format validation belongs to native code; the old envelope forwards it.
            for (account in listOf(ACCOUNT, "")) {
                val envelope = parseProviderCallEnvelope(
                    CenteralProvider.METHOD_REQUEST_FOR_ACCOUNT,
                    extras(account = account, generation = generation),
                )
                val probe = DispatchProbe()
                assertNull(envelope.expectedProviderGeneration)
                assertEquals("account-response", probe.execute(envelope))
                assertEquals(listOf("bootstrap", "account"), probe.events)
                assertEquals(listOf(NativeCall("account", listOf(APP_ID, REQUEST, account))), probe.calls)
            }
        }
    }

    @Test
    fun ownerMethodForwardsAllFourArgumentsAndOpaqueGenerationUnchanged() {
        val probe = DispatchProbe()
        val response = probe.dispatch(CenteralProvider.METHOD_REQUEST_FOR_OWNER, extras())

        assertEquals("owner-response", response)
        assertEquals(listOf("bootstrap", "owner"), probe.events)
        assertEquals(
            listOf(NativeCall("owner", listOf(APP_ID, REQUEST, ACCOUNT, OPAQUE_GENERATION))),
            probe.calls,
        )
    }

    @Test
    fun ownerRejectionResponseIsReturnedVerbatimWithoutLegacyRetry() {
        // This fake response checks dispatch behavior, not native generation enforcement.
        val rejected = """{"error":{"code":"provider_changed","message":"Provider changed"}}"""
        val probe = DispatchProbe(ownerResponse = rejected)

        assertEquals(rejected, probe.dispatch(CenteralProvider.METHOD_REQUEST_FOR_OWNER, extras()))
        assertEquals(listOf("bootstrap", "owner"), probe.events)
        assertEquals(listOf(NativeCall("owner", listOf(APP_ID, REQUEST, ACCOUNT, OPAQUE_GENERATION))), probe.calls)
    }

    @Test
    fun ownerFailureIsPreservedWithoutLegacyRetry() {
        val failure = IllegalStateException("owner transport failed")
        val probe = DispatchProbe(ownerFailure = failure)

        assertSame(
            failure,
            assertThrows(IllegalStateException::class.java) {
                probe.dispatch(CenteralProvider.METHOD_REQUEST_FOR_OWNER, extras())
            },
        )
        assertEquals(listOf("bootstrap", "owner"), probe.events)
        assertEquals(listOf(NativeCall("owner", listOf(APP_ID, REQUEST, ACCOUNT, OPAQUE_GENERATION))), probe.calls)
    }

    @Test
    fun bootstrapFailureStopsEveryNativeDispatch() {
        for (method in METHODS) {
            val failure = IllegalStateException("bootstrap failed")
            val probe = DispatchProbe(bootstrapFailure = failure)

            assertSame(
                failure,
                assertThrows(IllegalStateException::class.java) { probe.dispatch(method, extras()) },
            )
            assertEquals(listOf("bootstrap"), probe.events)
            assertEquals(emptyList<NativeCall>(), probe.calls)
        }
    }

    @Test
    fun deniedProviderPermissionStopsOwnerBootstrapAndNativeDispatch() {
        val envelope = parseProviderCallEnvelope(CenteralProvider.METHOD_REQUEST_FOR_OWNER, extras())
        val probe = DispatchProbe()
        val denied = SecurityException("Centeral access is required")
        var permissionChecks = 0

        assertSame(
            denied,
            assertThrows(SecurityException::class.java) {
                withProviderCallPermission(
                    callerUid = 20001,
                    providerUid = 10001,
                    enforcePermission = {
                        permissionChecks += 1
                        throw denied
                    },
                ) {
                    probe.execute(envelope)
                }
            },
        )
        assertEquals(1, permissionChecks)
        assertEquals(emptyList<String>(), probe.events)
        assertEquals(emptyList<NativeCall>(), probe.calls)
    }

    @Test
    fun parsedOwnerEnvelopeDoesNotRetargetWhenOriginalExtrasChange() {
        val bundle = extras()
        val envelope = parseProviderCallEnvelope(CenteralProvider.METHOD_REQUEST_FOR_OWNER, bundle)
        bundle.putString(CenteralProvider.KEY_APP_ID, "another.application")
        bundle.putString(CenteralProvider.KEY_REQUEST, """{"operation":"changed"}""")
        bundle.putString(CenteralProvider.KEY_EXPECTED_ACCOUNT, "cd".repeat(32))
        bundle.putString(CenteralProvider.KEY_EXPECTED_PROVIDER_GENERATION, "later-generation")
        val probe = DispatchProbe()

        assertEquals("owner-response", probe.execute(envelope))
        assertEquals(
            listOf(NativeCall("owner", listOf(APP_ID, REQUEST, ACCOUNT, OPAQUE_GENERATION))),
            probe.calls,
        )
    }

    private fun assertRejected(method: String, extras: Bundle?, expectedMessage: String) {
        val probe = DispatchProbe()
        val failure = assertThrows(IllegalArgumentException::class.java) {
            probe.dispatch(method, extras)
        }
        assertEquals(expectedMessage, failure.message)
        assertEquals(emptyList<String>(), probe.events)
        assertEquals(emptyList<NativeCall>(), probe.calls)
    }

    private fun extras(
        account: String? = ACCOUNT,
        generation: String? = OPAQUE_GENERATION,
    ): Bundle = Bundle().apply {
        putString(CenteralProvider.KEY_APP_ID, APP_ID)
        putString(CenteralProvider.KEY_REQUEST, REQUEST)
        if (account != null) putString(CenteralProvider.KEY_EXPECTED_ACCOUNT, account)
        if (generation != null) putString(CenteralProvider.KEY_EXPECTED_PROVIDER_GENERATION, generation)
    }

    private data class NativeCall(val method: String, val arguments: List<String>)

    private class DispatchProbe(
        private val bootstrapFailure: RuntimeException? = null,
        private val ownerFailure: RuntimeException? = null,
        private val ownerResponse: String = "owner-response",
    ) {
        val events = mutableListOf<String>()
        val calls = mutableListOf<NativeCall>()

        fun dispatch(method: String, extras: Bundle?): String =
            execute(parseProviderCallEnvelope(method, extras))

        fun execute(envelope: ProviderCallEnvelope): String = envelope.execute(
            bootstrap = {
                events += "bootstrap"
                bootstrapFailure?.let { throw it }
            },
            request = { appId, request ->
                record("unbound", appId, request)
                "unbound-response"
            },
            requestForAccount = { appId, request, account ->
                record("account", appId, request, account)
                "account-response"
            },
            requestForOwner = { appId, request, account, generation ->
                record("owner", appId, request, account, generation)
                ownerFailure?.let { throw it }
                ownerResponse
            },
        )

        private fun record(method: String, vararg arguments: String) {
            events += method
            calls += NativeCall(method, arguments.toList())
        }
    }

    companion object {
        private const val APP_ID = "com.smallthingz.centeralsync.qa"
        private val ACCOUNT = "ab".repeat(32)
        private const val REQUEST = """{"operation":"get_identity","note":" exact payload "}"""
        private const val OPAQUE_GENERATION = " provider:epoch/7!? "
        private val METHODS = listOf(
            CenteralProvider.METHOD_REQUEST,
            CenteralProvider.METHOD_REQUEST_FOR_ACCOUNT,
            CenteralProvider.METHOD_REQUEST_FOR_OWNER,
        )
    }
}
