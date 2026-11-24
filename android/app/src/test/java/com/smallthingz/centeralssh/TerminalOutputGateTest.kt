package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

class TerminalOutputGateTest {
    @Test
    fun outputWaitsForItsOwnConsumptionAcknowledgement() {
        val gate = TerminalOutputGate()
        val posted = CountDownLatch(1)
        val sequence = AtomicLong()
        val delivery = FutureTask {
            gate.deliver(byteArrayOf(1, 2, 3)) { bytes, id ->
                assertArrayEquals(byteArrayOf(1, 2, 3), bytes)
                sequence.set(id)
                posted.countDown()
            }
        }
        val thread = Thread(delivery)
        try {
            thread.start()
            assertTrue(posted.await(2, TimeUnit.SECONDS))
            gate.consumed(sequence.get() + 1)
            assertFalse(delivery.isDone)
            gate.consumed(sequence.get())
            delivery.get(2, TimeUnit.SECONDS)
        } finally { gate.close(); thread.join(2_000) }
    }

    @Test
    fun disposalReleasesAChunkWaitingOnAFrozenViewAndRejectsLaterOutput() {
        val gate = TerminalOutputGate()
        val posted = CountDownLatch(1)
        val delivery = FutureTask { gate.deliver(byteArrayOf(1)) { _, _ -> posted.countDown() } }
        val thread = Thread(delivery)
        try {
            thread.start()
            assertTrue(posted.await(2, TimeUnit.SECONDS))
            gate.close()
            delivery.get(2, TimeUnit.SECONDS)
            gate.deliver(byteArrayOf(2)) { _, _ -> fail("Output posted after disposal") }
        } finally { gate.close(); thread.join(2_000) }
    }
}
