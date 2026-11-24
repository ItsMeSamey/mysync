package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

class TerminalConnectionOwnerTest {
    private val host = HostRecord("service", "Shell", "account", "device", "Remote", "tunnel")

    @Test
    fun teardownDuringAcquisitionClosesTheReturnedForwardWithoutDelivery() {
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val released = CountDownLatch(1)
        var delivered = false
        val lease = java.net.Socket()
        val acquired = LocalForward("owned", "127.0.0.1", 1234, "captured-account", lease)
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        val owner = TerminalConnectionOwner(
            open = { entered.countDown(); check(unblock.await(2, TimeUnit.SECONDS)); acquired },
            release = {
                assertSame(acquired, it)
                assertEquals("captured-account", it.accountId)
                assertSame(lease, it.lifetimeLease)
                released.countDown()
            },
            dispatch = { it() },
            releaseFailure = { throw AssertionError(it) },
            worker = worker,
        )
        var primaryFailure: Throwable? = null
        try {
            assertTrue(owner.connect(host) { delivered = true })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertFalse(owner.connect(host) { fail("Duplicate connection admitted") })
            owner.close()
            unblock.countDown()
            assertTrue(released.await(2, TimeUnit.SECONDS))
            assertTrue(worker.awaitTermination(2, TimeUnit.SECONDS))
            assertFalse(delivered)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            unblock.countDown()
            try {
                owner.close()
                assertTrue(worker.awaitTermination(2, TimeUnit.SECONDS))
            } catch (cleanup: Throwable) {
                if (primaryFailure != null) primaryFailure.addSuppressed(cleanup) else throw cleanup
            } finally {
                lease.close()
            }
        }
    }

    @Test
    fun disconnectMakesQueuedDeliveryStaleAndAllowsAFreshAttempt() {
        val callbacks = java.util.concurrent.LinkedBlockingQueue<() -> Unit>()
        val releases = java.util.concurrent.LinkedBlockingQueue<LocalForward>()
        val acquired = listOf(
            LocalForward("1", "127.0.0.1", 1234, "account-before-turnover"),
            LocalForward("2", "127.0.0.1", 1234, "account-after-turnover"),
        )
        var nextId = 0
        val owner = TerminalConnectionOwner(
            open = { acquired[nextId++] },
            release = { releases.put(it) },
            dispatch = { callbacks.put(it) },
            releaseFailure = { throw AssertionError(it) },
        )
        try {
            assertTrue(owner.connect(host) { fail("Stale connection delivered") })
            val stale = callbacks.poll(2, TimeUnit.SECONDS) ?: error("No callback queued")
            owner.disconnect()
            stale()
            assertSame(acquired[0], releases.poll(2, TimeUnit.SECONDS))
            var delivered: LocalForward? = null
            assertTrue(owner.connect(host) { delivered = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No fresh callback queued"))()
            assertEquals("2", delivered?.id)
            assertSame(acquired[1], delivered)
            owner.disconnect()
            assertSame(acquired[1], releases.poll(2, TimeUnit.SECONDS))
        } finally { owner.close() }
    }

    @Test
    fun queuedCancelledAttemptNeverCallsTheProvider() {
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val released = CountDownLatch(1)
        val opens = java.util.concurrent.atomic.AtomicInteger()
        val acquired = LocalForward("first", "127.0.0.1", 1234, "captured-account")
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        val owner = TerminalConnectionOwner(
            open = { opens.incrementAndGet(); entered.countDown(); check(unblock.await(2, TimeUnit.SECONDS)); acquired },
            release = { assertSame(acquired, it); released.countDown() },
            dispatch = { it() },
            releaseFailure = { throw AssertionError(it) },
            worker = worker,
        )
        try {
            assertTrue(owner.connect(host) { fail("First stale callback") })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            owner.disconnect()
            assertTrue(owner.connect(host) { fail("Queued stale callback") })
            val drained = worker.submit { }
            owner.close()
            unblock.countDown()
            assertTrue(released.await(2, TimeUnit.SECONDS))
            drained.get(2, TimeUnit.SECONDS)
            assertEquals(1, opens.get())
        } finally { unblock.countDown(); owner.close() }
    }

    @Test
    fun queuedOldTerminalEndCannotDisconnectTheRetriedForward() {
        val callbacks = java.util.concurrent.LinkedBlockingQueue<() -> Unit>()
        val operations = java.util.concurrent.LinkedBlockingQueue<String>()
        val acquired = java.util.concurrent.ConcurrentHashMap<String, LocalForward>()
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        var nextId = 0
        val owner = TerminalConnectionOwner(
            open = {
                val id = (++nextId).toString()
                operations.put("open:$id")
                LocalForward(id, "127.0.0.1", 1234, "captured-account-$id").also { acquired[id] = it }
            },
            release = {
                assertSame(acquired[it.id], it)
                assertEquals("captured-account-${it.id}", it.accountId)
                operations.put("release:${it.id}")
            },
            dispatch = { callbacks.put(it) },
            releaseFailure = { throw AssertionError(it) },
            worker = worker,
        )
        try {
            var first: LocalForward? = null
            assertTrue(owner.connect(host) { first = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No first callback"))()
            val oldId = first!!.id
            // Back/error cleanup occurs while the old pane's close callback is queued.
            val queuedOldEnd = { owner.disconnectIfCurrent(oldId) }
            owner.disconnect()
            var current: LocalForward? = null
            assertTrue(owner.connect(host) { current = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No retry callback"))()
            val newId = current!!.id
            assertNotEquals(oldId, newId)
            assertFalse(queuedOldEnd())
            assertFalse(owner.connect(host) { fail("Current forward was disconnected by old callback") })
            assertTrue(owner.disconnectIfCurrent(newId))
            assertFalse(owner.disconnectIfCurrent(newId))
            worker.submit {}.get(2, TimeUnit.SECONDS)
            assertEquals(listOf("open:$oldId", "release:$oldId", "open:$newId", "release:$newId"), operations.toList())
        } finally { owner.close() }
    }

    @Test
    fun staleClosedPaneEndCannotCancelPendingReconnectAndFailureAllowsRetry() {
        val callbacks = java.util.concurrent.LinkedBlockingQueue<() -> Unit>()
        val operations = java.util.concurrent.LinkedBlockingQueue<String>()
        val acquired = java.util.concurrent.ConcurrentHashMap<String, LocalForward>()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        var nextId = 0
        val owner = TerminalConnectionOwner(
            open = { requested ->
                assertEquals(host, requested)
                val id = (++nextId).toString()
                operations.put("open:$id")
                if (id == "2") {
                    entered.countDown()
                    check(unblock.await(2, TimeUnit.SECONDS))
                    error("Host is offline")
                }
                LocalForward(id, "127.0.0.1", 1234, "captured-account-$id").also { acquired[id] = it }
            },
            release = {
                assertSame(acquired[it.id], it)
                assertEquals("captured-account-${it.id}", it.accountId)
                operations.put("release:${it.id}")
            },
            dispatch = { callbacks.put(it) },
            releaseFailure = { throw AssertionError(it) },
            worker = worker,
        )
        try {
            var first: LocalForward? = null
            assertTrue(owner.connect(host) { first = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No first callback"))()
            val oldId = first!!.id
            assertTrue(owner.disconnectIfCurrent(oldId))

            var failure: Throwable? = null
            assertTrue(owner.connect(host) { failure = it.exceptionOrNull() })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            // The displayed transcript still has oldId, but the owner is acquiring a new forward.
            assertFalse(owner.disconnectIfCurrent(oldId))
            assertFalse(owner.connect(host) { fail("Duplicate reconnect admitted") })
            unblock.countDown()
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No failed-reconnect callback"))()
            assertEquals("Host is offline", failure?.message)

            var fresh: LocalForward? = null
            assertTrue(owner.connect(host) { fresh = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No fresh callback after failure"))()
            assertEquals("3", fresh?.id)
            assertTrue(owner.disconnectIfCurrent(fresh!!.id))
            worker.submit {}.get(2, TimeUnit.SECONDS)
            assertEquals(
                listOf("open:1", "release:1", "open:2", "open:3", "release:3"),
                operations.toList(),
            )
        } finally {
            unblock.countDown()
            owner.close()
            assertTrue(worker.awaitTermination(2, TimeUnit.SECONDS))
        }
    }

    @Test
    fun screenCloseDuringPendingReconnectReleasesItsResultAndAllowsFreshSession() {
        val callbacks = java.util.concurrent.LinkedBlockingQueue<() -> Unit>()
        val operations = java.util.concurrent.LinkedBlockingQueue<String>()
        val acquired = java.util.concurrent.ConcurrentHashMap<String, LocalForward>()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        var nextId = 0
        val owner = TerminalConnectionOwner(
            open = {
                val id = (++nextId).toString()
                operations.put("open:$id")
                if (id == "2") {
                    entered.countDown()
                    check(unblock.await(2, TimeUnit.SECONDS))
                }
                LocalForward(id, "127.0.0.1", 1234, "captured-account-$id").also { acquired[id] = it }
            },
            release = {
                assertSame(acquired[it.id], it)
                assertEquals("captured-account-${it.id}", it.accountId)
                operations.put("release:${it.id}")
            },
            dispatch = { callbacks.put(it) },
            releaseFailure = { throw AssertionError(it) },
            worker = worker,
        )
        try {
            var first: LocalForward? = null
            assertTrue(owner.connect(host) { first = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No first callback"))()
            assertTrue(owner.disconnectIfCurrent(first!!.id))

            assertTrue(owner.connect(host) { fail("Closed screen received its pending reconnect") })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            // Screen Close must cancel the generation even though no forward is accepted yet.
            owner.disconnect()
            var fresh: LocalForward? = null
            assertTrue(owner.connect(host) { fresh = it.getOrThrow() })
            unblock.countDown()
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No fresh-session callback"))()
            assertEquals("3", fresh?.id)
            assertTrue(owner.disconnectIfCurrent(fresh!!.id))
            worker.submit {}.get(2, TimeUnit.SECONDS)
            assertTrue(callbacks.isEmpty())
            assertEquals(
                listOf("open:1", "release:1", "open:2", "release:2", "open:3", "release:3"),
                operations.toList(),
            )
        } finally {
            unblock.countDown()
            owner.close()
            assertTrue(worker.awaitTermination(2, TimeUnit.SECONDS))
        }
    }

}
