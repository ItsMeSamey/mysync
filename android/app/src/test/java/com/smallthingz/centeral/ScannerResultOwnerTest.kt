package com.smallthingz.centeral

import java.util.ArrayDeque
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ScannerResultOwnerTest {
    private class Fixture {
        val pending = ArrayDeque<() -> Unit>()
        val delivered = mutableListOf<String>()
        var current = true
        var lifecycleChecks = 0
        val owner = ScannerResultOwner(
            dispatch = { pending.addLast(it) },
            isCurrent = { lifecycleChecks++; current },
        )

        fun submit(value: String): Boolean = owner.submit { delivered.add(value) }
        fun drain() {
            while (pending.isNotEmpty()) pending.removeFirst().invoke()
        }
    }

    @Test
    fun currentResultWaitsForMainDeliveryAndCompletesOnlyOnce() {
        val f = Fixture()
        assertTrue(f.submit("scan"))
        assertFalse(f.owner.accepting)
        assertTrue(f.delivered.isEmpty())
        assertEquals(0, f.lifecycleChecks)
        assertFalse(f.submit("duplicate"))
        f.drain()
        assertEquals(listOf("scan"), f.delivered)
        assertEquals(1, f.lifecycleChecks)
        assertFalse(f.submit("late error"))
    }

    @Test
    fun decodeCompletingAfterDestructionCannotQueueAResult() {
        val f = Fixture()
        // A native decode may ignore interruption and return after onDestroy closes ownership.
        val completeDecode = { f.submit("old frame") }
        f.owner.close()
        assertFalse(completeDecode())
        assertTrue(f.pending.isEmpty())
        assertTrue(f.delivered.isEmpty())
        assertEquals(0, f.lifecycleChecks)
    }

    @Test
    fun destructionInvalidatesAnAlreadyQueuedSuccess() {
        val f = Fixture()
        assertTrue(f.submit("queued scan"))
        assertEquals(1, f.pending.size)
        f.owner.close()
        f.drain()
        assertTrue(f.delivered.isEmpty())
        assertEquals(0, f.lifecycleChecks)
        assertFalse(f.submit("late camera error"))
    }

    @Test
    fun finishingIsRecheckedAtDeliveryEvenBeforeDestruction() {
        val f = Fixture()
        assertTrue(f.submit("queued error"))
        // The Activity can already be finishing before its onDestroy callback executes.
        f.current = false
        assertEquals(0, f.lifecycleChecks)
        f.drain()
        assertEquals(1, f.lifecycleChecks)
        assertTrue(f.delivered.isEmpty())
        assertFalse(f.owner.accepting)
    }

    @Test
    fun replacementOwnerRejectsOldCallbackAndAcceptsItsOwnFrame() {
        val old = Fixture()
        assertTrue(old.submit("old activity frame"))
        old.owner.close()
        val replacement = Fixture()
        assertTrue(replacement.submit("replacement frame"))
        old.drain()
        assertTrue(old.delivered.isEmpty())
        assertTrue(replacement.delivered.isEmpty())
        replacement.drain()
        assertEquals(listOf("replacement frame"), replacement.delivered)
    }

    @Test
    fun successAndCameraFailureShareOneClaimAndCancelWinsBeforeDelivery() {
        for (first in listOf("success", "camera failure")) {
            val f = Fixture()
            assertTrue(f.submit(first))
            assertFalse(f.submit(if (first == "success") "camera failure" else "success"))
            // Every Activity.finish path closes ownership, including Cancel and Back.
            f.owner.close()
            f.drain()
            assertTrue(f.delivered.isEmpty())
            assertFalse(f.submit("after cancel"))
        }
    }

    @Test
    fun closeDuringDispatchDropsOldFrameAfterReplacementOnSameQueue() {
        val queue = LinkedBlockingQueue<() -> Unit>()
        val enteredDispatch = CountDownLatch(1)
        val allowPost = CountDownLatch(1)
        val delivered = mutableListOf<String>()
        val decoder = Executors.newSingleThreadExecutor()
        val old = ScannerResultOwner(
            dispatch = { callback ->
                enteredDispatch.countDown()
                check(allowPost.await(5, TimeUnit.SECONDS))
                queue.add(callback)
            },
            isCurrent = { error("A closed scanner must reject delivery before checking its Activity") },
        )
        try {
            val decoding = decoder.submit<Boolean> { old.submit { delivered.add("old") } }
            assertTrue(enteredDispatch.await(5, TimeUnit.SECONDS))
            old.close()
            ScannerResultOwner(dispatch = { queue.add(it) }, isCurrent = { true }).use { replacement ->
                assertTrue(replacement.submit { delivered.add("replacement") })
                allowPost.countDown()
                assertTrue(decoding.get(5, TimeUnit.SECONDS))
                assertEquals(2, queue.size)
                queue.remove().invoke()
                queue.remove().invoke()
                assertEquals(listOf("replacement"), delivered)
                assertFalse(old.accepting)
            }
        } finally {
            allowPost.countDown()
            old.close()
            decoder.shutdownNow()
            assertTrue(decoder.awaitTermination(5, TimeUnit.SECONDS))
        }
    }

    @Test
    fun immediateMainThreadDeliveryIsClosedBeforeCallbackReentry() {
        val delivered = mutableListOf<String>()
        lateinit var owner: ScannerResultOwner
        owner = ScannerResultOwner(dispatch = { it() }, isCurrent = { true })
        assertTrue(owner.submit {
            assertFalse(owner.accepting)
            assertFalse(owner.submit { delivered.add("reentered") })
            owner.close() // completeScanner calls Activity.finish, which closes this owner again.
            delivered.add("first")
        })
        assertEquals(listOf("first"), delivered)
        assertFalse(owner.submit { delivered.add("late") })
    }
}
