package com.smallthingz.centeral.network

import android.app.Application
import android.content.Intent
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.concurrent.atomic.AtomicBoolean

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, application = Application::class, sdk = [35])
class VpnAdmissionTest {
    private val application get() = RuntimeEnvironment.getApplication()
    private val owner = VpnOwner("a".repeat(64), 1, "original-provider")
    private val exit = VpnExit("b".repeat(64), "exit-device", VpnAccess.INTERNET_ONLY)
    @After fun closeReservedSlot() { VpnRun.stopActive("Test reservation closed") }
    private fun reserve() = VpnRun.reserve(application, owner, exit) { true }
    @Test fun delayedCancelledStartCannotStopTheNewerAttachedOwner() {
        val a = reserve(); VpnRun.cancelUnstarted(a, "Cancelled")
        val b = reserve()
        // Attach without calling onCreate: this test starts no native Provider or VPN interface.
        val service = Robolectric.buildService(CenteralVpnService::class.java).get()
        assertSame(b, VpnRun.attach(b.token, service))
        service.onStartCommand(Intent(application, CenteralVpnService::class.java).setAction(CenteralVpnService.START).putExtra("slot", a.token), 0, 17)
        assertTrue(VpnRun.hasAttachedOwner(service)); assertFalse(shadowOf(service).isStoppedBySelf)
    }
    @Test fun transitionInvalidatesQueuedStartAndFencesWorkerLaunch() {
        val pending = reserve(); val lease = VpnRun.beginTransition(application)
        try {
            val service = Robolectric.buildService(CenteralVpnService::class.java).get()
            assertNull(VpnRun.attach(pending.token, service))
            val ran = AtomicBoolean(false); val worker = Thread { ran.set(true) }
            assertFalse(VpnRun.launch(pending, worker)); assertFalse(ran.get()); assertEquals(Thread.State.NEW, worker.state)
            try { reserve(); fail("Transition must hold admission") } catch (_: IllegalStateException) { }
        } finally { lease.close(); lease.close() }
        val next = reserve(); assertNotEquals(pending.token, next.token)
    }
    @Test fun cancelledUiRevisionNeverAllocatesAQueuedStart() {
        try { VpnRun.reserve(application, owner, exit) { false }; fail("Cancelled request was admitted") } catch (_: IllegalStateException) { }
        val next = reserve(); assertFalse(next.disabled.get())
    }
    @Test fun stopBeforeAndroidDeliveryInvalidatesOnlyThatReservation() {
        val pending = reserve(); VpnRun.stopActive("Explicit Stop")
        val service = Robolectric.buildService(CenteralVpnService::class.java).get()
        assertNull(VpnRun.attach(pending.token, service))
        val next = reserve(); assertSame(next, VpnRun.attach(next.token, service))
    }
    @Test fun oldCompletionCannotRetireOrInspectReplacementCleanupWorker() {
        val slot = reserve()
        val original = Thread { }
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val replacement = Thread { entered.countDown(); release.await() }
        synchronized(VpnRun) { slot.worker = original }
        original.start(); original.join(5_000); assertFalse(original.isAlive)
        synchronized(VpnRun) { slot.worker = replacement }
        replacement.start()
        try {
            assertTrue(entered.await(5, java.util.concurrent.TimeUnit.SECONDS))
            // Deterministic ordering: old writer ended, replacement is alive,
            // then the delayed old observer delivers its exact completion.
            VpnRun.joined(slot, original)
            assertSame(replacement, slot.worker); assertTrue(replacement.isAlive)
            try { reserve(); fail("Old completion released the live replacement owner") }
            catch (_: IllegalStateException) { }
        } finally {
            release.countDown(); replacement.join(5_000)
            assertFalse(replacement.isAlive)
            slot.sessionClosed = true // this admission-only fixture created no session
            VpnRun.joined(slot, replacement)
        }
        val next = reserve(); assertNotSame(slot, next)
    }

}
