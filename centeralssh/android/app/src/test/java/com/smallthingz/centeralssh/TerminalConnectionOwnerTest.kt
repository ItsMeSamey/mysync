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
        val owner = TerminalConnectionOwner(
            open = { entered.countDown(); check(unblock.await(2, TimeUnit.SECONDS)); LocalForward("owned", "127.0.0.1", 1234) },
            release = { assertEquals("owned", it); released.countDown() },
            dispatch = { it() },
            releaseFailure = { throw AssertionError(it) },
        )
        try {
            assertTrue(owner.connect(host) { delivered = true })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertFalse(owner.connect(host) { fail("Duplicate connection admitted") })
            owner.close()
            unblock.countDown()
            assertTrue(released.await(2, TimeUnit.SECONDS))
            assertFalse(delivered)
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun disconnectMakesQueuedDeliveryStaleAndAllowsAFreshAttempt() {
        val callbacks = java.util.concurrent.LinkedBlockingQueue<() -> Unit>()
        val releases = java.util.concurrent.LinkedBlockingQueue<String>()
        var nextId = 0
        val owner = TerminalConnectionOwner(
            open = { LocalForward((++nextId).toString(), "127.0.0.1", 1234) },
            release = { releases.put(it) },
            dispatch = { callbacks.put(it) },
            releaseFailure = { throw AssertionError(it) },
        )
        try {
            assertTrue(owner.connect(host) { fail("Stale connection delivered") })
            val stale = callbacks.poll(2, TimeUnit.SECONDS) ?: error("No callback queued")
            owner.disconnect()
            stale()
            assertEquals("1", releases.poll(2, TimeUnit.SECONDS))
            var delivered: LocalForward? = null
            assertTrue(owner.connect(host) { delivered = it.getOrThrow() })
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No fresh callback queued"))()
            assertEquals("2", delivered?.id)
            owner.disconnect()
            assertEquals("2", releases.poll(2, TimeUnit.SECONDS))
        } finally { owner.close() }
    }

    @Test
    fun queuedCancelledAttemptNeverCallsTheProvider() {
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val released = CountDownLatch(1)
        val opens = java.util.concurrent.atomic.AtomicInteger()
        val worker = java.util.concurrent.Executors.newSingleThreadExecutor()
        val owner = TerminalConnectionOwner(
            open = { opens.incrementAndGet(); entered.countDown(); check(unblock.await(2, TimeUnit.SECONDS)); LocalForward("first", "127.0.0.1", 1234) },
            release = { released.countDown() },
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
}
