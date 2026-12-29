// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.Closeable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class PendingTest {
    @Test fun cancellationBeforeWritingClosesAndNeverCrossesBoundary() {
        val state = Pending<ByteArray>(null)
        val closed = CountDownLatch(1)
        assertTrue(state.install(Closeable { closed.countDown() }))
        assertTrue(state.stop(Result.Cancelled))
        assertSame(Result.Cancelled, state.future.get(2, TimeUnit.SECONDS))
        assertTrue(closed.await(2, TimeUnit.SECONDS))
        assertFalse(state.effect())
        assertFalse(state.stop(Result.Cancelled))
    }
    @Test fun interruptionAfterEffectIsUnknownAndExactlyOneCloseRequested() {
        val state = Pending<Unit>(null)
        val count = AtomicInteger()
        val closed = CountDownLatch(1)
        assertTrue(state.install(Closeable { count.incrementAndGet(); closed.countDown() }))
        assertTrue(state.effect())
        assertTrue(state.stop(Result.TimedOut))
        assertSame(Result.Unknown, state.future.get(2, TimeUnit.SECONDS))
        assertTrue(closed.await(2, TimeUnit.SECONDS))
        assertFalse(state.finish(Result.Ok(Unit)))
        assertFalse(state.stop(Result.Cancelled))
        assertEquals(1, count.get())
    }
    @Test fun completedResponseWinsOverLateCancellation() {
        val state = Pending<Unit>(null)
        assertTrue(state.effect())
        assertTrue(state.finish(Result.Ok(Unit)))
        assertFalse(state.stop(Result.TimedOut))
        assertEquals(Result.Ok(Unit), state.future.get(2, TimeUnit.SECONDS))
    }
    @Test fun timeoutBeforeOpenRejectsLateDescriptorInstallation() {
        val state = Pending<Unit>(null)
        assertTrue(state.stop(Result.TimedOut))
        assertFalse(state.install(Closeable { fail("Unowned connection") }))
        assertSame(Result.TimedOut, state.future.get(2, TimeUnit.SECONDS))
    }
}
