// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.Closeable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicBoolean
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
    @Test fun replacePhaseDeadlineDoesNotLetOldTimerRetireOriginal() {
        val state=Pending<Unit>(null)
        assertTrue(state.armTimeout(100))
        assertTrue(state.armTimeout(2000))
        java.util.concurrent.CountDownLatch(1).await(300,TimeUnit.MILLISECONDS)
        assertTrue(state.active())
        assertFalse(state.future.isDone)
        assertTrue(state.finish(Result.Ok(Unit)))
        assertFalse(state.armTimeout(100))
        assertEquals(Result.Ok(Unit),state.future.get(2,TimeUnit.SECONDS))
    }
    @Test fun replacementDeadlineExpiresExactCurrentOperation(){
        val state=Pending<Unit>(null)
        assertTrue(state.armTimeout(2000))
        assertTrue(state.effect())
        assertTrue(state.armTimeout(50))
        assertSame(Result.Unknown,state.future.get(2,TimeUnit.SECONDS))
        assertFalse(state.armTimeout(100))
    }
    @Test fun timeoutBeforeOpenRejectsLateDescriptorInstallation() {
        val state = Pending<Unit>(null)
        assertTrue(state.stop(Result.TimedOut))
        assertFalse(state.install(Closeable { fail("Unowned connection") }))
        assertSame(Result.TimedOut, state.future.get(2, TimeUnit.SECONDS))
    }
    @Test fun retainedOwnerRetiresBeforeUnknownCompletionEvenIfPhysicalCloseDelayed() {
        val state=Pending<Unit>(null);val retired=AtomicBoolean(false)
        val closeEntered=CountDownLatch(1);val allowClose=CountDownLatch(1)
        assertTrue(state.install(Closeable{closeEntered.countDown();allowClose.await(2,TimeUnit.SECONDS)},retired))
        assertTrue(state.effect())
        try {
            assertTrue(state.stop(Result.Cancelled))
            assertSame(Result.Unknown,state.future.get(2,TimeUnit.SECONDS))
            assertTrue(retired.get())
            assertTrue(closeEntered.await(2,TimeUnit.SECONDS))
            assertFalse(state.stop(Result.Cancelled))
        } finally { allowClose.countDown() }
    }
    @Test fun completedRetainedCommandCannotRetireOriginalWithLateCancel() {
        val state=Pending<Unit>(null);val retired=AtomicBoolean(false)
        assertTrue(state.install(Closeable{fail("Completed command closed original")},retired))
        assertTrue(state.effect());assertTrue(state.finish(Result.Ok(Unit)))
        assertFalse(state.stop(Result.Cancelled));assertFalse(retired.get())
    }

}
