package com.smallthingz.centeral

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread
import org.junit.Assert.*
import org.junit.Test

class BuiltinRequestAdmissionTest {
    private class Fixture(
        dispatch: (() -> Unit) -> Unit = { it() },
    ) : AutoCloseable {
        val owner = AccountOperationOwner(bootstrap = { "account-a" }, signedOut = "", dispatch = dispatch)
        val worker: Thread

        init {
            check(owner.reconcile())
            worker = owner.executeBuiltin({ it.identity == "account-a" }) { Thread.currentThread() }
        }

        override fun close() {
            owner.close()
            worker.join(5_000)
            assertFalse("Account worker did not close", worker.isAlive)
        }
    }

    private class Call<T>(body: () -> T) {
        private val result = LinkedBlockingQueue<Result<T>>()
        val caller = thread(name = "Centeral-builtin-test") { result.offer(runCatching(body)) }

        fun result(): Result<T> {
            val value = result.poll(5, TimeUnit.SECONDS)
                ?: throw AssertionError("Built-in request caller did not settle")
            caller.join(5_000)
            assertFalse("Built-in request caller did not close", caller.isAlive)
            return value
        }

        fun join() {
            caller.join(5_000)
            assertFalse("Built-in request caller did not close", caller.isAlive)
        }
    }

    private fun awaitState(owner: AccountOperationOwner<String>, predicate: (AccountOperationState<String>) -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        while (!predicate(owner.snapshot()) && System.nanoTime() < deadline) Thread.sleep(1)
        assertTrue("Account state did not settle", predicate(owner.snapshot()))
    }

    private fun awaitWaiting(call: Call<*>) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        while (call.caller.state != Thread.State.WAITING && System.nanoTime() < deadline) Thread.sleep(1)
        assertEquals("Caller must have queued its request before the transition", Thread.State.WAITING, call.caller.state)
    }

    @Test
    fun enteredRequestReturnsBeforeLogoutAndDoesNotHoldTheOwnerLock() {
        val fixture = Fixture()
        val owner = fixture.owner
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val logoutEntered = CountDownLatch(1)
        val order = CopyOnWriteArrayList<String>()
        val request = Call {
            owner.executeBuiltin({ it.identity == "account-a" }) {
                order.add("request entered")
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                order.add("request returned")
                "owned-forward"
            }
        }
        var logout: Call<Boolean>? = null
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            logout = Call {
                owner.submit(AccountOperation.Logout) {
                    order.add("logout entered")
                    logoutEntered.countDown()
                    ""
                }
            }
            assertTrue(logout.result().getOrThrow())
            assertEquals(AccountOperation.Logout, owner.snapshot().operation)
            assertEquals(1L, logoutEntered.count)
            release.countDown()
            assertEquals("owned-forward", request.result().getOrThrow())
            assertTrue(logoutEntered.await(5, TimeUnit.SECONDS))
            awaitState(owner) { it.identity == "" && it.operation == null }
            assertEquals(listOf("request entered", "request returned", "logout entered"), order.toList())
        } finally {
            release.countDown()
            request.join()
            logout?.join()
            fixture.close()
        }
    }

    @Test
    fun queuedRequestIsRejectedWhenAnAccountTransitionWasAcceptedBeforeEntry() {
        val fixture = Fixture()
        val owner = fixture.owner
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val secondRan = AtomicBoolean()
        val first = Call {
            owner.executeBuiltin({ it.identity == "account-a" }) {
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                "first-result"
            }
        }
        var second: Call<String>? = null
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            val original = owner.snapshot()
            second = Call {
                owner.executeBuiltin({
                    it.identity == original.identity && it.accountGeneration == original.accountGeneration
                }) {
                    secondRan.set(true)
                    "stale-result"
                }
            }
            awaitWaiting(second)
            assertTrue(owner.submit(AccountOperation.Logout) { "" })
            release.countDown()
            assertEquals("first-result", first.result().getOrThrow())
            assertTrue(second.result().exceptionOrNull() is IllegalStateException)
            assertFalse(secondRan.get())
            awaitState(owner) { it.identity == "" && it.operation == null }
        } finally {
            release.countDown()
            first.join()
            second?.join()
            fixture.close()
        }
    }

    @Test
    fun oldUiGenerationCannotEnterAfterSameAccountLogoutAndRestore() {
        val fixture = Fixture()
        val owner = fixture.owner
        try {
            val original = owner.snapshot()
            assertTrue(owner.submit(AccountOperation.Logout) { "" })
            awaitState(owner) { it.identity == "" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Restore) { "account-a" })
            awaitState(owner) { it.identity == "account-a" && it.operation == null }
            val entered = AtomicBoolean()
            val failure = runCatching {
                owner.executeBuiltin({
                    it.identity == original.identity && it.accountGeneration == original.accountGeneration
                }) { entered.set(true) }
            }.exceptionOrNull()
            assertTrue(failure is IllegalStateException)
            assertFalse(entered.get())
            assertEquals("durable-sync", owner.executeBuiltin({ it.identity == "account-a" }) { "durable-sync" })
        } finally {
            fixture.close()
        }
    }

    @Test
    fun closeRejectsQueuedWorkButRetainsTheResultOfEnteredWork() {
        val fixture = Fixture()
        val owner = fixture.owner
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val secondRan = AtomicBoolean()
        val first = Call {
            owner.executeBuiltin({ it.identity == "account-a" }) {
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                "owned-forward"
            }
        }
        var second: Call<Boolean>? = null
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            second = Call { owner.executeBuiltin({ true }) { secondRan.getAndSet(true) } }
            awaitWaiting(second)
            owner.close()
            release.countDown()
            assertEquals("owned-forward", first.result().getOrThrow())
            assertTrue(second.result().exceptionOrNull() is IllegalStateException)
            assertFalse(secondRan.get())
            assertTrue(runCatching { owner.executeBuiltin({ true }) { "late" } }.exceptionOrNull() is IllegalStateException)
        } finally {
            release.countDown()
            first.join()
            second?.join()
            fixture.close()
        }
    }

    @Test
    fun interruptionDoesNotLoseEnteredResultAndIsRestoredToCaller() {
        val fixture = Fixture()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val interruptedAfterReturn = AtomicBoolean()
        val call = Call {
            val result = fixture.owner.executeBuiltin({ it.identity == "account-a" }) {
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                "owned-forward"
            }
            interruptedAfterReturn.set(Thread.currentThread().isInterrupted)
            result
        }
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            call.caller.interrupt()
            release.countDown()
            assertEquals("owned-forward", call.result().getOrThrow())
            assertTrue(interruptedAfterReturn.get())
        } finally {
            release.countDown()
            call.join()
            fixture.close()
        }
    }

    @Test
    fun nestedWorkerCallFailsInsteadOfDeadlockingAndOriginalFailureIsPreserved() {
        val fixture = Fixture()
        try {
            val nested = fixture.owner.executeBuiltin({ true }) {
                runCatching { fixture.owner.executeBuiltin({ true }) { "unreachable" } }.exceptionOrNull()
            }
            assertTrue(nested is IllegalStateException)
            val failure = IllegalArgumentException("fixture request failure")
            assertSame(failure, runCatching {
                fixture.owner.executeBuiltin({ true }) { throw failure }
            }.exceptionOrNull())
        } finally {
            fixture.close()
        }
    }

    @Test
    fun observerCallbackHoldingOwnerLockFailsInsteadOfBlockingItsAdmission() {
        val deliveries = LinkedBlockingQueue<() -> Unit>()
        val fixture = Fixture { deliveries.put(it) }
        val failure = AtomicReference<Throwable?>()
        val called = CountDownLatch(1)
        val subscription = fixture.owner.subscribe {
            failure.set(runCatching {
                fixture.owner.executeBuiltin({ true }) { "unreachable" }
            }.exceptionOrNull())
            called.countDown()
        }
        var driver: Call<Unit>? = null
        try {
            fixture.owner.executeBuiltin({ true }) { Unit }
            driver = Call {
                while (called.count != 0L) {
                    val next = deliveries.poll(5, TimeUnit.SECONDS)
                        ?: throw AssertionError("Observer delivery did not arrive")
                    next.invoke()
                }
            }
            driver.result().getOrThrow()
            assertTrue(failure.get() is IllegalStateException)
        } finally {
            subscription.close()
            driver?.join()
            fixture.close()
        }
    }
}
