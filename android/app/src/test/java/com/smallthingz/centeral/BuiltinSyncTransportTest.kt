package com.smallthingz.centeral

import com.smallthingz.centeralsync.SyncOwnerChangedException
import org.json.JSONException
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class BuiltinSyncTransportTest {
    @Test
    fun unboundIdentityDiscoveryDoesNotCaptureAnOperation() {
        val backend = FakeOwnerBoundary()

        assertEquals(IDENTITY_RESPONSE, backend.transport.request(IDENTITY_REQUEST, null))

        assertEquals(listOf(IDENTITY_REQUEST), backend.identityRequests)
        assertTrue(backend.captures.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun unboundMutationsAndAccountRequestsNeverReachTheBackend() {
        val backend = FakeOwnerBoundary()

        assertThrows(IllegalStateException::class.java) {
            backend.transport.request(MUTATION, null)
        }
        assertThrows(IllegalStateException::class.java) {
            backend.transport.request(IDENTITY_REQUEST, ACCOUNT)
        }

        assertTrue(backend.identityRequests.isEmpty())
        assertTrue(backend.captures.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun oneScopeCapturesNormalizedAccountOnceAndKeepsExactOwnerAndRequest() {
        val backend = FakeOwnerBoundary()
        val admitted = backend.current
        val scoped = backend.transport.forAccount(ACCOUNT.uppercase())
        val request = """{ "operation": "register_resource", "id": "folder-one" }"""

        assertEquals(RESPONSE, scoped.request(request, ACCOUNT.uppercase()))
        assertEquals(RESPONSE, scoped.request(IDENTITY_REQUEST, ACCOUNT))

        assertEquals(listOf(ACCOUNT), backend.captures)
        assertEquals(listOf(admitted, admitted), backend.attempts)
        assertEquals(listOf(request, IDENTITY_REQUEST), backend.effects)
        assertTrue(backend.identityRequests.isEmpty())
    }

    @Test
    fun rebindingSameAccountOnScopedTransportNeverRefreshesItsOwner() {
        val backend = FakeOwnerBoundary()
        val scoped = backend.transport.forAccount(ACCOUNT)
        val admitted = backend.current
        backend.current = admitted.copy(accountGeneration = admitted.accountGeneration + 1)

        assertSame(scoped, scoped.forAccount(ACCOUNT.uppercase()))
        assertThrows(IllegalStateException::class.java) {
            scoped.request(MUTATION, ACCOUNT)
        }

        assertEquals(listOf(ACCOUNT), backend.captures)
        assertEquals(listOf(admitted), backend.attempts)
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun queuedUiOperationCannotCaptureAReplacementAccountEpoch() {
        val backend = FakeOwnerBoundary()
        val renderedGeneration = backend.current.accountGeneration
        backend.current = backend.current.copy(
            accountGeneration = renderedGeneration + 2,
            providerGeneration = "provider-after-queued-login",
        )

        assertThrows(IllegalStateException::class.java) {
            backend.transport.forAccount(ACCOUNT, renderedGeneration)
        }
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())

        val fresh = backend.transport.forAccount(ACCOUNT, backend.current.accountGeneration)
        assertEquals(RESPONSE, fresh.request(MUTATION, ACCOUNT))
        assertEquals(listOf(renderedGeneration, backend.current.accountGeneration), backend.captureExpectations)
        assertEquals(listOf(MUTATION), backend.effects)
    }

    @Test
    fun captureResultMustStillMatchTheRequestedUiEpoch() {
        val backend = FakeOwnerBoundary()
        val expectedGeneration = backend.current.accountGeneration
        backend.capturedOverride = backend.current.copy(accountGeneration = expectedGeneration + 1)

        assertThrows(IllegalStateException::class.java) {
            backend.transport.forAccount(ACCOUNT, expectedGeneration)
        }

        assertEquals(listOf(expectedGeneration), backend.captureExpectations)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun scopedTransportCannotRebindToAnotherUiEpochForTheSameAccount() {
        val backend = FakeOwnerBoundary()
        val epoch = backend.current.accountGeneration
        val scoped = backend.transport.forAccount(ACCOUNT, epoch)

        assertSame(scoped, scoped.forAccount(ACCOUNT, epoch))
        assertThrows(IllegalStateException::class.java) {
            scoped.forAccount(ACCOUNT, epoch + 1)
        }

        assertEquals(listOf(epoch), backend.captureExpectations)
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun scopedTransportRejectsDifferentAndMissingAccountsBeforeDispatch() {
        val backend = FakeOwnerBoundary()
        val scoped = backend.transport.forAccount(ACCOUNT)

        assertThrows(IllegalStateException::class.java) {
            scoped.request(MUTATION, OTHER_ACCOUNT)
        }
        assertThrows(IllegalStateException::class.java) {
            scoped.request(MUTATION, null)
        }
        assertThrows(IllegalStateException::class.java) {
            scoped.forAccount(OTHER_ACCOUNT)
        }

        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun sameAccountReloginRejectsOldOperationAndOnlyFreshOperationCanMutate() {
        val backend = FakeOwnerBoundary()
        val old = backend.transport.forAccount(ACCOUNT)
        val oldOwner = backend.current
        assertEquals(RESPONSE, old.request(IDENTITY_REQUEST, ACCOUNT))
        backend.current = oldOwner.copy(
            accountGeneration = oldOwner.accountGeneration + 2,
            providerGeneration = "provider-after-relogin",
        )
        val newOwner = backend.current
        val effectsBeforeRestart = backend.effects.toList()

        assertThrows(IllegalStateException::class.java) {
            old.request(MUTATION, ACCOUNT)
        }
        assertEquals(effectsBeforeRestart, backend.effects)
        assertEquals(listOf(ACCOUNT), backend.captures)

        val fresh = backend.transport.forAccount(ACCOUNT)
        assertEquals(RESPONSE, fresh.request(MUTATION, ACCOUNT))
        assertThrows(IllegalStateException::class.java) {
            old.request(MUTATION, ACCOUNT)
        }

        assertEquals(listOf(ACCOUNT, ACCOUNT), backend.captures)
        assertEquals(listOf(oldOwner, oldOwner, newOwner, oldOwner), backend.attempts)
        assertEquals(listOf(IDENTITY_REQUEST, MUTATION), backend.effects)
        assertTrue(backend.identityRequests.isEmpty())
    }

    @Test
    fun nativeProviderReplacementRejectsOldOperationEvenWhenAccountEpochIsUnchanged() {
        val backend = FakeOwnerBoundary()
        val old = backend.transport.forAccount(ACCOUNT)
        val oldOwner = backend.current
        backend.current = oldOwner.copy(providerGeneration = "replacement-provider")
        val newOwner = backend.current

        assertThrows(IllegalStateException::class.java) {
            old.request(MUTATION, ACCOUNT)
        }
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.effects.isEmpty())

        val fresh = backend.transport.forAccount(ACCOUNT)
        assertEquals(RESPONSE, fresh.request(MUTATION, ACCOUNT))
        assertSame(old, old.forAccount(ACCOUNT))
        assertThrows(IllegalStateException::class.java) {
            old.request(MUTATION, ACCOUNT)
        }

        assertEquals(listOf(ACCOUNT, ACCOUNT), backend.captures)
        assertEquals(listOf(oldOwner, newOwner, oldOwner), backend.attempts)
        assertEquals(listOf(MUTATION), backend.effects)
    }

    @Test
    fun dispatchFailurePropagatesWithoutRecaptureReplayOrUnboundFallback() {
        for ((original, kind) in listOf(
            IllegalStateException("IPC protocol error: fixture-private-payload") to BuiltinSyncFailureKind.Unavailable,
            IllegalStateException("I/O error: fixture-private-path") to BuiltinSyncFailureKind.Unavailable,
            IllegalStateException("JSON error: fixture-private-payload") to BuiltinSyncFailureKind.Unavailable,
            SecurityException("fixture-private-permission-detail") to BuiltinSyncFailureKind.Permission,
        )) {
            val backend = FakeOwnerBoundary()
            backend.dispatchFailure = original
            val scoped = backend.transport.forAccount(ACCOUNT)
            val failure = assertThrows(BuiltinSyncProviderFailure::class.java) { scoped.request(MUTATION, ACCOUNT) }
            assertEquals(kind, failure.kind)
            assertEquals(kind.presentation, failure.message)
            assertSame(original, failure.cause)
            assertFalse(failure.message.orEmpty().contains("fixture-private"))
            assertEquals(listOf(ACCOUNT), backend.captures)
            assertEquals(listOf(backend.current), backend.attempts)
            assertTrue(backend.identityRequests.isEmpty())
            assertTrue(backend.effects.isEmpty())
        }
        for (original in listOf(
            java.util.concurrent.CancellationException("cancelled fixture"),
            android.os.OperationCanceledException("cancelled fixture"),
            InterruptedException("interrupted fixture"),
            SyncOwnerChangedException("The admitted owner changed"),
        )) {
            val backend = FakeOwnerBoundary()
            backend.dispatchFailure = original
            val scoped = backend.transport.forAccount(ACCOUNT)
            val interruptedBefore = Thread.currentThread().isInterrupted
            assertSame(original, assertThrows(Exception::class.java) { scoped.request(MUTATION, ACCOUNT) })
            assertEquals(interruptedBefore, Thread.currentThread().isInterrupted)
            assertEquals(listOf(backend.current), backend.attempts)
            assertTrue(backend.effects.isEmpty())
            assertTrue(backend.identityRequests.isEmpty())
        }
        // A lost/null response is failure even when the owned call may already have had an effect.
        val backend = FakeOwnerBoundary().apply { dispatchResponse = null }
        val scoped = backend.transport.forAccount(ACCOUNT)
        val nullReply = assertThrows(BuiltinSyncProviderFailure::class.java) { scoped.request(MUTATION, ACCOUNT) }
        assertEquals(BuiltinSyncFailureKind.InvalidResponse, nullReply.kind)
        assertEquals(listOf(MUTATION), backend.effects)
        assertEquals(listOf(backend.current), backend.attempts)
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.identityRequests.isEmpty())
    }

    @Test
    fun failedCaptureReturnsNoScopeAndPerformsNoRequest() {
        val backend = FakeOwnerBoundary()
        val expected = IllegalStateException("provider unavailable")
        backend.captureFailure = expected

        assertSame(expected, assertThrows(IllegalStateException::class.java) {
            backend.transport.forAccount(ACCOUNT)
        })

        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.identityRequests.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun invalidAccountIdsCannotCaptureAnOwner() {
        val backend = FakeOwnerBoundary()

        for (invalid in listOf("", "a".repeat(63), "g".repeat(64), " $ACCOUNT")) {
            assertThrows(IllegalArgumentException::class.java) {
                backend.transport.forAccount(invalid)
            }
        }

        assertTrue(backend.captures.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun invalidCapturedTupleCannotCreateAScope() {
        for (invalid in listOf(
            BuiltinSyncOwner(OTHER_ACCOUNT, 3, "provider-one"),
            BuiltinSyncOwner(ACCOUNT, -1, "provider-one"),
            BuiltinSyncOwner(ACCOUNT, 3, ""),
            BuiltinSyncOwner(ACCOUNT, 3, "   "),
        )) {
            val backend = FakeOwnerBoundary()
            backend.capturedOverride = invalid

            assertThrows(IllegalStateException::class.java) {
                backend.transport.forAccount(ACCOUNT)
            }

            assertEquals(listOf(ACCOUNT), backend.captures)
            assertTrue(backend.attempts.isEmpty())
            assertTrue(backend.effects.isEmpty())
        }
    }

    @Test
    fun validIdentityResponsePreservesTheAdmittedAccountAndBothExactGenerations() {
        val response = identityResponse(ACCOUNT.uppercase(), "opaque-provider-instance")

        val owner = parseBuiltinSyncOwner(ACCOUNT, 42, response)

        assertEquals(BuiltinSyncOwner(ACCOUNT, 42, "opaque-provider-instance"), owner)
    }

    @Test
    fun structuredErrorResponseNeverBecomesAnOwnerEvenWhenIdentityFieldsArePresent() {
        for (tag in listOf("response", "result")) {
            val response = JSONObject(identityResponse(ACCOUNT, "provider-one"))
                .put(tag, "error")
                .apply { getJSONObject("data").put("message", "Provider is closing") }

            val failure = assertThrows(IllegalStateException::class.java) {
                parseBuiltinSyncOwner(ACCOUNT, 4, response.toString())
            }

            assertEquals(BuiltinSyncFailureKind.Rejected.presentation, failure.message)
            assertEquals(BuiltinSyncFailureKind.Rejected, (failure as BuiltinSyncProviderFailure).kind)
        }
    }

    @Test
    fun mismatchedOrMissingIdentityResponseCannotBindAnOperation() {
        for (response in listOf(
            identityResponse(OTHER_ACCOUNT, "provider-one"),
            """{"response":"identity","provider_generation":"provider-one"}""",
            """{"response":"identity","data":{},"provider_generation":"provider-one"}""",
        )) {
            assertThrows(IllegalStateException::class.java) {
                parseBuiltinSyncOwner(ACCOUNT, 4, response)
            }
        }
    }

    @Test
    fun missingBlankNullOrNonStringProviderGenerationCannotBindAnOperation() {
        val responses = listOf(
            JSONObject(identityResponse(ACCOUNT, "provider-one")).apply { remove("provider_generation") },
            JSONObject(identityResponse(ACCOUNT, "")),
            JSONObject(identityResponse(ACCOUNT, "  ")),
            JSONObject(identityResponse(ACCOUNT, "provider-one")).put("provider_generation", JSONObject.NULL),
            JSONObject(identityResponse(ACCOUNT, "provider-one")).put("provider_generation", 42),
        )

        for (response in responses) {
            assertThrows(IllegalStateException::class.java) {
                parseBuiltinSyncOwner(ACCOUNT, 4, response.toString())
            }
        }
    }

    @Test
    fun malformedIdentityResponseFailsWithoutCreatingAnOwner() {
        val failure = assertThrows(BuiltinSyncProviderFailure::class.java) {
            parseBuiltinSyncOwner(ACCOUNT, 4, "{fixture-private-payload")
        }
        assertEquals(BuiltinSyncFailureKind.InvalidResponse, failure.kind)
        assertTrue(failure.cause is JSONException)
        assertEquals(BuiltinSyncFailureKind.InvalidResponse.presentation, failure.message)
        assertFalse(failure.message.orEmpty().contains("fixture-private"))
    }

    @Test
    fun providerTokenIsAbsentUntilBoundAndTheBoundTokenNeverRefreshes() {
        val backend = FakeOwnerBoundary()
        assertNull(backend.transport.providerGeneration)
        val scoped = backend.transport.forAccount(ACCOUNT)
        val capturedToken = backend.current.providerGeneration
        backend.current = backend.current.copy(providerGeneration = "replacement-provider")

        assertEquals(capturedToken, scoped.providerGeneration)
        assertSame(scoped, scoped.forAccount(ACCOUNT))
        assertEquals(capturedToken, scoped.providerGeneration)
        assertNull(backend.transport.providerGeneration)
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun captureReceivesAndPreservesTheExpectedProviderToken() {
        val backend = FakeOwnerBoundary()
        val expectedToken = backend.current.providerGeneration
        val scoped = backend.transport.forAccount(ACCOUNT, expectedProviderGeneration = expectedToken)

        assertEquals(RESPONSE, scoped.request(MUTATION, ACCOUNT))

        assertEquals(listOf(expectedToken), backend.captureProviderExpectations)
        assertEquals(listOf<Long?>(null), backend.captureExpectations)
        assertEquals(expectedToken, scoped.providerGeneration)
        assertEquals(listOf(backend.current), backend.attempts)
        assertEquals(listOf(MUTATION), backend.effects)
    }

    @Test
    fun staleExpectedProviderTokenCannotBecomeANewOperationOrMutate() {
        val backend = FakeOwnerBoundary()
        val oldToken = backend.current.providerGeneration
        backend.current = backend.current.copy(providerGeneration = "replacement-provider")

        assertThrows(SyncOwnerChangedException::class.java) {
            backend.transport.forAccount(ACCOUNT, expectedProviderGeneration = oldToken)
        }

        assertEquals(listOf(oldToken), backend.captureProviderExpectations)
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.identityRequests.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun captureResultMustStillMatchTheRequestedProviderToken() {
        val backend = FakeOwnerBoundary()
        val expectedToken = backend.current.providerGeneration
        backend.capturedOverride = backend.current.copy(providerGeneration = "unexpected-provider")

        assertThrows(IllegalStateException::class.java) {
            backend.transport.forAccount(ACCOUNT, expectedProviderGeneration = expectedToken)
        }

        assertEquals(listOf(expectedToken), backend.captureProviderExpectations)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun blankExpectedProviderTokenIsRejectedBeforeCapture() {
        val backend = FakeOwnerBoundary()

        for (invalid in listOf("", "  ")) {
            assertThrows(IllegalStateException::class.java) {
                backend.transport.forAccount(ACCOUNT, expectedProviderGeneration = invalid)
            }
        }

        assertTrue(backend.captures.isEmpty())
        assertTrue(backend.captureProviderExpectations.isEmpty())
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun scopedTransportCannotAdoptAnotherProviderToken() {
        val backend = FakeOwnerBoundary()
        val capturedToken = backend.current.providerGeneration
        val scoped = backend.transport.forAccount(ACCOUNT, expectedProviderGeneration = capturedToken)

        assertSame(scoped, scoped.forAccount(ACCOUNT, expectedProviderGeneration = capturedToken))
        assertThrows(IllegalStateException::class.java) {
            scoped.forAccount(ACCOUNT, expectedProviderGeneration = "replacement-provider")
        }

        assertEquals(capturedToken, scoped.providerGeneration)
        assertEquals(listOf(capturedToken), backend.captureProviderExpectations)
        assertEquals(listOf(ACCOUNT), backend.captures)
        assertTrue(backend.attempts.isEmpty())
        assertTrue(backend.effects.isEmpty())
    }

    @Test
    fun structuredAccountAndProviderChangesProduceTypedOwnerFailures() {
        for (code in listOf("account_changed", "provider_changed")) {
            for (tag in listOf("response", "result")) {
                val response = JSONObject(identityResponse(ACCOUNT, "provider-one"))
                    .put(tag, "error")
                    .apply { getJSONObject("data").put("code", code).put("message", "Owner changed") }

                val failure = assertThrows(SyncOwnerChangedException::class.java) {
                    parseBuiltinSyncOwner(ACCOUNT, 4, response.toString(), "provider-one")
                }

                assertEquals(if (code == "account_changed")
                    "The Centeral account changed. Start a new sync operation."
                    else "The Centeral provider changed. Start a new sync operation.", failure.message)
            }
        }
    }

    @Test
    fun unrelatedProviderErrorsRemainOrdinaryFailures() {
        for (code in listOf<Any>("not_found", "permission_denied", "", "future_code", 7, JSONObject.NULL)) {
            val response = JSONObject(identityResponse(ACCOUNT, "provider-one"))
                .put("response", "error")
                .apply { getJSONObject("data").put("code", code).put("message", "Ordinary request failure") }

            val failure = assertThrows(IllegalStateException::class.java) {
                parseBuiltinSyncOwner(ACCOUNT, 4, response.toString(), "provider-one")
            }

            assertFalse(failure is SyncOwnerChangedException)
            val expected = when (code) {
                "permission_denied" -> BuiltinSyncFailureKind.Permission
                "not_found" -> BuiltinSyncFailureKind.Unavailable
                else -> BuiltinSyncFailureKind.Rejected
            }
            assertEquals(expected, (failure as BuiltinSyncProviderFailure).kind)
            assertEquals(expected.presentation, failure.message)
        }
    }

    @Test
    fun parsedOwnerMustMatchTheExactExpectedProviderToken() {
        val expectedToken = "provider-instance-A"
        val response = identityResponse(ACCOUNT, expectedToken)

        assertEquals(
            BuiltinSyncOwner(ACCOUNT, 4, expectedToken),
            parseBuiltinSyncOwner(ACCOUNT, 4, response, expectedToken),
        )
        assertThrows(SyncOwnerChangedException::class.java) {
            parseBuiltinSyncOwner(ACCOUNT, 4, response, "provider-instance-a")
        }
    }

    @Test
    fun changedIdentityInOwnerResponseProducesTypedOwnerFailure() {
        assertThrows(SyncOwnerChangedException::class.java) {
            parseBuiltinSyncOwner(ACCOUNT, 4, identityResponse(OTHER_ACCOUNT, "provider-one"), "provider-one")
        }
    }

    // This is a deterministic effect-boundary fake. Real JNI admission is tested separately.
    private class FakeOwnerBoundary {
        var current = BuiltinSyncOwner(ACCOUNT, 7, "provider-one")
        var capturedOverride: BuiltinSyncOwner? = null
        var captureFailure: RuntimeException? = null
        var dispatchFailure: Exception? = null
        var dispatchResponse: String? = RESPONSE
        val captures = mutableListOf<String>()
        val captureExpectations = mutableListOf<Long?>()
        val captureProviderExpectations = mutableListOf<String?>()
        val identityRequests = mutableListOf<String>()
        val attempts = mutableListOf<BuiltinSyncOwner>()
        val effects = mutableListOf<String>()

        val transport = BuiltinSyncTransport(
            identityRequest = { request ->
                identityRequests += request
                IDENTITY_RESPONSE
            },
            captureOwner = { account, expectedGeneration, expectedProviderGeneration ->
                captures += account
                captureExpectations += expectedGeneration
                captureProviderExpectations += expectedProviderGeneration
                if (expectedProviderGeneration != null && current.providerGeneration != expectedProviderGeneration) {
                    throw SyncOwnerChangedException("The queued operation belongs to an earlier provider instance.")
                }
                check(expectedGeneration == null || current.accountGeneration == expectedGeneration) {
                    "The queued operation belongs to an earlier account epoch."
                }
                captureFailure?.let { throw it }
                capturedOverride ?: current.copy(accountId = account)
            },
            requestOwned = { request, owner ->
                attempts += owner
                check(owner == current) { "This operation no longer owns the account and provider." }
                // Same narrow boundary as BuiltinProviderRequests: owner checks stay outside.
                builtinSyncNativeResponse {
                    dispatchFailure?.let { throw it }
                    effects += request
                    dispatchResponse
                }
            },
        )
    }

    private companion object {
        val ACCOUNT = "ab".repeat(32)
        val OTHER_ACCOUNT = "cd".repeat(32)
        const val IDENTITY_REQUEST = """{"operation":"get_identity"}"""
        const val MUTATION = """{"operation":"register_resource","id":"folder-one"}"""
        const val RESPONSE = """{"response":"ok"}"""
        const val IDENTITY_RESPONSE = """{"response":"identity"}"""

        fun identityResponse(account: String, providerGeneration: String): String =
            JSONObject()
                .put("response", "identity")
                .put("data", JSONObject().put("public_key", account))
                .put("provider_generation", providerGeneration)
                .toString()
    }
}
