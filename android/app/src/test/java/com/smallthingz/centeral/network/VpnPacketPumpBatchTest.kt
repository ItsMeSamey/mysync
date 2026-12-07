package com.smallthingz.centeral.network

import java.util.concurrent.Callable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class VpnPacketPumpBatchTest {
    @Test fun multipleOutgoingBatchesProgressWithoutReplyOrIdleTimerRelease() {
        val batch = VpnPacketPumpBatch()
        val releaseIdleTimer = CountDownLatch(1)
        val thirdBatchAdmitted = CountDownLatch(1)
        val admitted = ArrayList<List<ByteArray>>()
        val executor = Executors.newSingleThreadExecutor()
        val job = executor.submit(Callable {
            repeat(3) { sequence ->
                repeat(16) { packet -> batch.outgoing.add(byteArrayOf(sequence.toByte(), packet.toByte())) }
                assertTrue(batch.exchange(
                    send = { packets ->
                        admitted.add(packets.map { it.copyOf() })
                        if (admitted.size == 3) thirdBatchAdmitted.countDown()
                        true
                    },
                    poll = { _, timeout ->
                        // No replies exist. A timed receive cannot complete until the
                        // independently controlled idle timer is released by the test.
                        if (timeout > 0) check(releaseIdleTimer.await(5, TimeUnit.SECONDS))
                        emptyList()
                    },
                ).isEmpty())
            }
        })
        try {
            assertTrue("Outgoing progress waited for an unrelated incoming deadline",
                thirdBatchAdmitted.await(2, TimeUnit.SECONDS))
            job.get(2, TimeUnit.SECONDS)
            assertEquals(3, admitted.size)
            admitted.forEachIndexed { sequence, packets ->
                assertEquals(16, packets.size)
                packets.forEachIndexed { packet, bytes ->
                    assertArrayEquals(byteArrayOf(sequence.toByte(), packet.toByte()), bytes)
                }
            }
            assertTrue(batch.outgoing.isEmpty())
        } finally {
            releaseIdleTimer.countDown()
            executor.shutdown()
            assertTrue("Owned test worker did not join", executor.awaitTermination(6, TimeUnit.SECONDS))
        }
    }

    @Test fun idleIterationWaitsForOwnedWakeInsteadOfSpinning() {
        val batch = VpnPacketPumpBatch()
        val entered = CountDownLatch(1)
        val wake = CountDownLatch(1)
        val polls = AtomicInteger()
        val executor = Executors.newSingleThreadExecutor()
        val job = executor.submit(Callable {
            batch.exchange(
                send = { error("No outgoing batch exists") },
                poll = { _, timeout ->
                    check(timeout > 0) { "Idle receive must retain a bounded wait" }
                    polls.incrementAndGet(); entered.countDown()
                    check(wake.await(5, TimeUnit.SECONDS))
                    emptyList()
                },
            )
        })
        try {
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertFalse(job.isDone)
            assertEquals(1, polls.get())
            wake.countDown() // Models the original receive owner waking for stop/closure.
            assertTrue(job.get(2, TimeUnit.SECONDS).isEmpty())
        } finally {
            wake.countDown(); executor.shutdown()
            assertTrue(executor.awaitTermination(6, TimeUnit.SECONDS))
        }
    }

    @Test fun backpressureRetainsOriginalBatchUntilOneAdmission() {
        val batch = VpnPacketPumpBatch()
        val original = ByteArray(32) { it.toByte() }
        batch.outgoing.add(original)
        val entered = CountDownLatch(1)
        val wake = CountDownLatch(1)
        val sends = AtomicInteger()
        val executor = Executors.newSingleThreadExecutor()
        val job = executor.submit(Callable {
            val send: (List<ByteArray>) -> Boolean = { packets ->
                assertEquals(1, packets.size); assertSame(original, packets.single())
                sends.incrementAndGet() == 2
            }
            val poll: (Int, Int) -> List<ByteArray> = { _, timeout ->
                if (timeout > 0) { entered.countDown(); check(wake.await(5, TimeUnit.SECONDS)) }
                emptyList()
            }
            batch.exchange(send, poll)
            batch.exchange(send, poll)
        })
        try {
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertEquals(1, sends.get())
            assertSame(original, batch.outgoing.single())
            assertFalse(job.isDone)
            wake.countDown()
            job.get(2, TimeUnit.SECONDS)
            assertEquals(2, sends.get())
            assertTrue(batch.outgoing.isEmpty())
        } finally {
            wake.countDown(); executor.shutdown()
            assertTrue(executor.awaitTermination(6, TimeUnit.SECONDS))
        }
    }

    @Test fun receiveFailureAfterAdmissionDoesNotRestoreOrReplayTheBatch() {
        val batch = VpnPacketPumpBatch()
        batch.outgoing.add(byteArrayOf(1, 2, 3))
        val failure = IllegalStateException("Original receive failed")
        var sends = 0
        try {
            batch.exchange(send = { sends++; true }, poll = { _, _ -> throw failure })
            fail("Original failure was swallowed")
        } catch (actual: IllegalStateException) { assertSame(failure, actual) }
        assertTrue(batch.outgoing.isEmpty())
        batch.exchange(send = { sends++; true }, poll = { _, _ -> emptyList() })
        assertEquals(1, sends)
    }

    @Test fun uncertainSendFailurePreservesBatchWithoutPollingOrAutomaticReplay() {
        val batch = VpnPacketPumpBatch()
        val original = byteArrayOf(1, 2, 3)
        batch.outgoing.add(original)
        val failure = IllegalStateException("Original send failed")
        var sends = 0
        try {
            batch.exchange(send = { sends++; throw failure }, poll = { _, _ -> error("Must not poll") })
            fail("Original failure was swallowed")
        } catch (actual: IllegalStateException) { assertSame(failure, actual) }
        assertEquals(1, sends)
        assertSame(original, batch.outgoing.single())
    }
}
