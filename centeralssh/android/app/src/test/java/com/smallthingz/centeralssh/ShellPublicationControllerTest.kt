package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

class ShellPublicationControllerTest {
    @Test
    fun recreatedScreenCannotRepublishWhileAnAcceptedStopContinues() {
        val store = AtomicReference<SavedShell?>(SavedShell("owned", "Shell"))
        val publishes = AtomicInteger()
        val stopEntered = CountDownLatch(1)
        val stopContinue = CountDownLatch(1)
        val stopped = CountDownLatch(1)
        val notifications = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { publishes.incrementAndGet() },
            stop = { stopEntered.countDown(); check(stopContinue.await(2, TimeUnit.SECONDS)); stopped.countDown() },
            dispatch = { it() },
        )
        var oldUnsubscribe: (() -> Unit)? = null
        var newUnsubscribe: (() -> Unit)? = null
        try {
            oldUnsubscribe = controller.observe { notifications.put(it) }
            assertTrue(controller.restore())
            awaitIdle(notifications)
            assertEquals(1, publishes.get())
            assertTrue(controller.stopExposing())
            assertTrue(stopEntered.await(2, TimeUnit.SECONDS))
            assertEquals(false, store.get()?.enabled)
            oldUnsubscribe.invoke()
            newUnsubscribe = controller.observe { notifications.put(it) }
            assertFalse(controller.restore())
            stopContinue.countDown()
            assertTrue(stopped.await(2, TimeUnit.SECONDS))
            val done = awaitIdle(notifications)
            assertNull(done.service)
            assertNull(store.get())
            assertEquals(1, publishes.get())
        } finally { stopContinue.countDown(); oldUnsubscribe?.invoke(); newUnsubscribe?.invoke(); controller.close() }
    }

    @Test
    fun failedStopPersistsDisabledIntentAndStartupRetriesStopInsteadOfPublication() {
        val store = AtomicReference<SavedShell?>(SavedShell("owned", "Shell"))
        val notices = LinkedBlockingQueue<PublicationState>()
        val first = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) }, publish = {},
            stop = { throw IllegalStateException("provider unavailable") }, dispatch = { it() },
        )
        try {
            first.observe { notices.put(it) }
            assertTrue(first.stopExposing())
            val failed = awaitIdle(notices)
            assertEquals("provider unavailable", failed.error)
            assertEquals(false, store.get()?.enabled)
        } finally { first.close() }
        val restored = LinkedBlockingQueue<PublicationState>()
        val second = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { fail("Disabled intent was published") }, stop = {}, dispatch = { it() },
        )
        try {
            second.observe { restored.put(it) }
            assertTrue(second.restore())
            assertNull(awaitIdle(restored).service)
            assertNull(store.get())
        } finally { second.close() }
    }

    @Test
    fun detachedObserverDoesNotReceiveQueuedTerminalDelivery() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        var delivered = 0
        val controller = ShellPublicationController({ null }, {}, {}, {}, { callbacks.put(it) })
        try {
            val unsubscribe = controller.observe { delivered++ }
            unsubscribe()
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No initial callback"))()
            assertEquals(0, delivered)
        } finally { controller.close() }
    }

    @Test
    fun publicationFailureRetainsTheIdentityForAReviewedRetry() {
        val store = AtomicReference<SavedShell?>()
        val notices = LinkedBlockingQueue<PublicationState>()
        val attempts = AtomicInteger()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { if (attempts.incrementAndGet() == 1) throw IllegalStateException("lost response") },
            stop = {}, dispatch = { it() },
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.expose("First"))
            val failed = awaitIdle(notices)
            val id = failed.service?.id ?: error("Pending identity was lost")
            assertEquals("lost response", failed.error)
            assertTrue(controller.expose("Reviewed"))
            val ready = awaitIdle(notices)
            assertEquals(id, ready.service?.id)
            assertEquals("Reviewed", ready.service?.name)
            assertTrue(ready.ready)
            assertFalse(controller.restore())
        } finally { controller.close() }
    }

    private fun awaitIdle(notices: LinkedBlockingQueue<PublicationState>): PublicationState {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        var sawBusy = false
        while (System.nanoTime() < deadline) {
            val state = notices.poll(1, TimeUnit.SECONDS) ?: continue
            if (state.busy) sawBusy = true
            else if (sawBusy) return state
        }
        error("Publication did not finish")
    }
}
