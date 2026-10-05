package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class AccountOperationOwnerTest {
    private fun awaitState(owner: AccountOperationOwner<String>, predicate: (AccountOperationState<String>) -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (!predicate(owner.snapshot()) && System.nanoTime() < deadline) Thread.sleep(1)
        assertTrue("Account state did not settle: ${owner.snapshot()}", predicate(owner.snapshot()))
    }

    @Test
    fun replacementActivityObservesPendingJoinAndItsCompletion() {
        val bootstrapCalls = AtomicInteger()
        val owner = AccountOperationOwner(
            bootstrap = { bootstrapCalls.incrementAndGet(); "signed-out" },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        val first = CopyOnWriteArrayList<AccountOperationState<String>>()
        val second = CopyOnWriteArrayList<AccountOperationState<String>>()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        try {
            val firstBinding = owner.subscribe { first.add(it) }
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                "joined"
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            firstBinding.close()
            val oldCount = first.size
            val secondBinding = owner.subscribe { second.add(it) }
            assertEquals(AccountOperation.Join, second.last().operation)
            assertFalse(owner.submit(AccountOperation.Create) { fail("Conflicting account creation"); "created" })
            assertFalse(owner.reconcile())
            assertEquals(1, bootstrapCalls.get())
            unblock.countDown()
            awaitState(owner) { it.identity == "joined" && it.operation == null }
            assertEquals("joined", second.last().identity)
            assertEquals(oldCount, first.size)
            secondBinding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun joinFailureWhileUnboundSurvivesRebindAndReconciliation() {
        val owner = AccountOperationOwner(bootstrap = { "signed-out" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        try {
            val binding = owner.subscribe {}
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                error("Pairing was declined")
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            binding.close()
            unblock.countDown()
            awaitState(owner) { it.operation == null && it.error == "Pairing was declined" }
            val replacement = CopyOnWriteArrayList<AccountOperationState<String>>()
            val newBinding = owner.subscribe { replacement.add(it) }
            awaitState(owner) { it.operation == null }
            assertEquals("Pairing was declined", owner.snapshot().error)
            assertEquals("signed-out", owner.snapshot().identity)
            assertTrue(replacement.any { it.error == "Pairing was declined" })
            owner.clearError()
            assertNull(owner.snapshot().error)
            newBinding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun disposedActivityDoesNotReceiveAlreadyQueuedCallbacks() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val owner = AccountOperationOwner(bootstrap = { "signed-out" }, signedOut = "signed-out", dispatch = { callbacks.put(it) })
        var obsoleteCallbacks = 0
        try {
            val binding = owner.subscribe { obsoleteCallbacks++ }
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            binding.close()
            while (true) (callbacks.poll() ?: break).invoke()
            assertEquals(0, obsoleteCallbacks)
            assertTrue(owner.submit(AccountOperation.Join) { "joined" })
            awaitState(owner) { it.identity == "joined" && it.operation == null }
            while (true) (callbacks.poll() ?: break).invoke()
            assertEquals(0, obsoleteCallbacks)
        } finally { owner.close() }
    }

    @Test
    fun bootstrapCannotOverlapAnAcceptedMutationOrDuplicateBootstrap() {
        val calls = AtomicInteger()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val owner = AccountOperationOwner(
            bootstrap = { calls.incrementAndGet(); entered.countDown(); check(unblock.await(3, TimeUnit.SECONDS)); "signed-out" },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        try {
            val first = owner.subscribe {}
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            val replacement = owner.subscribe {}
            assertFalse(owner.submit(AccountOperation.Join) { fail("Bootstrap overlap"); "joined" })
            assertEquals(1, calls.get())
            unblock.countDown()
            awaitState(owner) { it.operation == null && it.identity == "signed-out" }
            first.close()
            replacement.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }
}
