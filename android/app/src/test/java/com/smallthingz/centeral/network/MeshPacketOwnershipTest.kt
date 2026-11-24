package com.smallthingz.centeral.network

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class MeshPacketOwnershipTest {
    @Test fun wouldBlockRetainsOneWriteAndLostAckNeverRepeatsTunWrite() {
        val polls = AtomicInteger(); val writes = AtomicInteger(); val acknowledgments = AtomicInteger()
        val retained = AtomicBoolean(true)
        val lane = object : MeshPacketIo {
            override fun send(packet: ByteArray) = error("No outgoing packet in this case")
            override fun poll(): MeshTunWrite? { polls.incrementAndGet(); return MeshTunWrite(7, byteArrayOf(1,2,3)) }
            override fun settle(id: Long, written: Boolean) {
                assertEquals(7L, id); assertTrue(written)
                if (acknowledgments.incrementAndGet() == 1) error("Original acknowledgment was lost")
                retained.set(false)
            }
        }
        val pump = MeshWritePump(lane)
        repeat(3) { assertFalse(pump.step { false }) }
        assertTrue(retained.get()); assertEquals(1, polls.get()); assertEquals(0, acknowledgments.get())
        try { pump.step { writes.incrementAndGet(); true }; fail("Expected the lost acknowledgment") }
        catch (_: IllegalStateException) { }
        assertTrue(retained.get()); assertEquals(1, writes.get())
        assertTrue(pump.step { error("Must not repeat the original TUN write") })
        assertFalse(retained.get()); assertEquals(1, writes.get()); assertEquals(1, polls.get())
    }
    @Test fun actualWriterJoinPrecedesDescriptorCloseAndUnknownSettlement() {
        val entered = CountDownLatch(1); val release = CountDownLatch(1)
        val closed = AtomicBoolean(); val settled = AtomicBoolean()
        val failure = java.util.concurrent.atomic.AtomicReference<Throwable?>()
        val writer = Thread { entered.countDown(); release.await() }
        val cleanup = Thread {
            try { retireMeshWriter(writer, { closed.set(true); true }, { check(!writer.isAlive && closed.get()); settled.set(true) }) }
            catch (error: Throwable) { failure.set(error) }
        }
        writer.start()
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS)); cleanup.start()
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (cleanup.state != Thread.State.WAITING && System.nanoTime() < deadline) Thread.yield()
            assertEquals(Thread.State.WAITING, cleanup.state)
            assertFalse(closed.get()); assertFalse(settled.get())
        } finally { release.countDown(); writer.join(5_000); if (cleanup.state != Thread.State.NEW) cleanup.join(5_000) }
        assertFalse(writer.isAlive); assertFalse(cleanup.isAlive); assertNull(failure.get())
        assertTrue(closed.get()); assertTrue(settled.get())
    }
    @Test fun interruptedCleanupRetainsOriginalWriterAndFailedCloseCannotSettle() {
        val entered = CountDownLatch(1); val release = CountDownLatch(1)
        val settled = AtomicInteger(); val closes = AtomicInteger(); val interrupted = AtomicBoolean()
        val writer = Thread { entered.countDown(); release.await() }
        val cleanup = Thread {
            try { retireMeshWriter(writer, { closes.incrementAndGet(); true }, { settled.incrementAndGet() }) }
            catch (_: InterruptedException) { interrupted.set(true) }
        }
        writer.start()
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS)); cleanup.start()
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (cleanup.state != Thread.State.WAITING && System.nanoTime() < deadline) Thread.yield()
            assertEquals(Thread.State.WAITING, cleanup.state)
            cleanup.interrupt(); cleanup.join(5_000)
            assertFalse(cleanup.isAlive); assertTrue(interrupted.get()); assertTrue(writer.isAlive)
            assertEquals(0, closes.get()); assertEquals(0, settled.get())
        } finally { release.countDown(); writer.join(5_000); if (cleanup.state != Thread.State.NEW) cleanup.join(5_000) }
        assertFalse(writer.isAlive)
        try { retireMeshWriter(writer, { false }, { settled.incrementAndGet() }); fail("Failed close cannot settle") }
        catch (_: IllegalStateException) { }
        assertEquals(0, settled.get())
        retireMeshWriter(writer, { true }, { settled.incrementAndGet() })
        assertEquals(1, settled.get())
        // Registration can fail after entering Android. Retain the exact owner
        // before entering it, and do not settle Rust while unregister is uncertain.
        val registrations = AtomicInteger(); val removals = AtomicInteger(); val nativeSettlements = AtomicInteger()
        var retainedObservation: SubnetObservationRegistration? = null
        val observation = SubnetObservationRegistration(register = {
            check(retainedObservation != null)
            registrations.incrementAndGet(); error("Registration reply was lost after entry")
        }, unregister = {
            if (removals.incrementAndGet() == 1) error("Unregister outcome is unresolved")
        })
        retainedObservation = observation
        try { observation.start(); fail("Entered registration failure must remain visible") }
        catch (_: IllegalStateException) { }
        assertFalse(observation.isActive); assertFalse(observation.isClosed)
        try { observation.start(); fail("An uncertain registration cannot be repeated") }
        catch (_: IllegalStateException) { }
        assertEquals(1, registrations.get())
        try { retireMeshWriter(writer, { observation.close(); observation.isClosed }, { nativeSettlements.incrementAndGet() })
            fail("Unknown unregister must retain native cleanup") }
        catch (_: IllegalStateException) { }
        assertSame(observation, retainedObservation); assertFalse(observation.isClosed)
        assertEquals(0, nativeSettlements.get())
        retireMeshWriter(writer, { observation.close(); observation.isClosed }, { nativeSettlements.incrementAndGet() })
        assertTrue(observation.isClosed); assertEquals(1, nativeSettlements.get()); assertEquals(2, removals.get())
        observation.close(); assertEquals("Closed registration cleanup is idempotent", 2, removals.get())
    }
}
