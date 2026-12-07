package com.smallthingz.centeral

import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class AccountBootstrapObservationTest {
    @Test fun observationDoesNotStartBootstrapButSubscriptionDoes() {
        val calls = AtomicInteger()
        val completed = CompletableFuture<AccountOperationState<String>>()
        val owner = AccountOperationOwner(bootstrap = { calls.incrementAndGet(); "signed in" },
            signedOut = "signed out", dispatch = { it() })
        val observed = owner.observe { }
        try {
            assertNull(owner.snapshot().operation)
            assertNull(owner.snapshot().identity)
            assertEquals(0, calls.get())
            val subscribed = owner.subscribe { state ->
                if (state.identity == "signed in" && state.operation == null) completed.complete(state)
            }
            try {
                assertEquals("signed in", completed.get(3, TimeUnit.SECONDS).identity)
                assertEquals(1, calls.get())
            } finally { subscribed.close() }
        } finally { observed.close(); owner.close() }
    }

    @Test fun failedBootstrapUsesSignedOutIdentityAndClearErrorClearsDistinctMetadata() {
        val failed = CompletableFuture<AccountOperationState<String>>()
        val observations = CopyOnWriteArrayList<AccountOperationState<String>>()
        val owner = AccountOperationOwner<String>(bootstrap = { error("cold startup failure") },
            signedOut = "signed out", dispatch = { it() })
        val subscription = owner.subscribe { state ->
            observations += state
            if (state.operation == null && state.bootstrapError != null) failed.complete(state)
        }
        try {
            val result = failed.get(3, TimeUnit.SECONDS)
            assertEquals("signed out", result.identity)
            assertEquals("cold startup failure", result.error)
            assertEquals("cold startup failure", result.bootstrapError)
            owner.clearError()
            assertNull(owner.snapshot().error)
            assertNull(owner.snapshot().bootstrapError)
            assertNull(observations.last().bootstrapError)
        } finally { subscription.close(); owner.close() }
    }

    @Test fun successfulBootstrapDoesNotEraseSeparateAccountError() {
        val restored = CompletableFuture<AccountOperationState<String>>()
        val bootstrapped = CompletableFuture<AccountOperationState<String>>()
        val owner = AccountOperationOwner(bootstrap = { "signed in" }, signedOut = "signed out", dispatch = { it() })
        val subscription = owner.observe { state ->
            if (state.operation == null && state.error == "restore failure") {
                if (state.identity == "signed in") bootstrapped.complete(state) else restored.complete(state)
            }
        }
        try {
            assertTrue(owner.submit(AccountOperation.Restore) { error("restore failure") })
            restored.get(3, TimeUnit.SECONDS)
            assertTrue(owner.reconcile())
            val state = bootstrapped.get(3, TimeUnit.SECONDS)
            assertEquals("restore failure", state.error)
            assertNull(state.bootstrapError)
            assertEquals("signed in", state.identity)
        } finally { subscription.close(); owner.close() }
    }
}
