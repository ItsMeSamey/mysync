package com.smallthingz.centeral.network

import android.app.Application
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Actual VpnRun admission and original Thread ownership; no native session/descriptor is created. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, application = Application::class, sdk = [35])
class MeshTransitionTest {
    @Test fun scopedCleanupPreservesInternetAndFencesNewRolesThroughOriginalOwnerSettlement() {
        val application = RuntimeEnvironment.getApplication()
        val owner = VpnOwner("a".repeat(64), 1, "original-provider")
        val exit = VpnExit("b".repeat(64), "exit-device", VpnAccess.INTERNET_ONLY)
        val internet = VpnRun.reserve(application, owner, exit) { true }
        try {
            VpnRun.beginMeshTransition(application, owner).use {
                assertFalse("Mesh cleanup must not disable the Internet owner", internet.disabled.get())
                assertNull(VpnRun.meshStatus(owner))
                try { VpnRun.reserve(application, owner, exit) { true }; fail("Transition released admission") }
                catch (_: IllegalStateException) { }
            }
            assertFalse(internet.disabled.get())
        } finally { VpnRun.cancelUnstarted(internet, "Owned admission fixture ended") }

        for (subnetRole in listOf(false, true)) {
        val binding = JSONObject().put("account", owner.account)
            .put("provider_generation", owner.providerGeneration).put("owner", "c".repeat(32))
        val enrollment = MeshVpnEnrollment(owner, JSONObject().put("account", owner.account)
            .put("provider_generation", owner.providerGeneration).put("owner", "c".repeat(32)), 1, listOf("d".repeat(64)))
        val slot = if (subnetRole) VpnRun.reserveSubnet(application, SubnetVpnEnrollment(owner, binding, 1,
            "e".repeat(32), SubnetPacketExpectation(owner.account, "f".repeat(64), "d".repeat(64),
                "original-instance", "10.22.0.0/24", 1, 1, 10000))) { true }
            else VpnRun.reserveMesh(application, enrollment) { true }
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val writer = Thread {
            entered.countDown(); release.await()
            slot.sessionClosed = true // Admission-only fixture: no JNI call or session was ever made.
        }
        synchronized(VpnRun) { slot.worker = writer; slot.meshWriter = writer }
        var lease: MeshTransitionLease? = null
        var primary: Throwable? = null
        try {
            writer.start(); assertTrue(entered.await(5, TimeUnit.SECONDS))
            try { VpnRun.reserveMesh(application, enrollment) { true }; fail("A live original role was replaced") }
            catch (_: IllegalStateException) { }
            try { VpnRun.beginMeshTransition(application, owner.copy(providerGeneration = "other-provider")); fail("Foreign owner was accepted") }
            catch (_: IllegalStateException) { }
            assertFalse(slot.disabled.get())
            val originalLease = VpnRun.beginMeshTransition(application, owner).also { lease = it }
            assertTrue(slot.disabled.get())
            release.countDown()
            writer.join(6_000)
            assertFalse(writer.isAlive)
            slot.failure = "Owned mesh route failed"
            VpnRun.joined(slot, writer)
            assertNull("A terminal result is not a live mesh role", VpnRun.meshStatus(owner))
            assertEquals(VpnStatus.Failed("Owned mesh route failed"), VpnRun.meshOutcome(owner))
            assertNull(VpnRun.meshOutcome(owner.copy(providerGeneration = "other-provider")))
            // Even after writer closure, the caller still owns native cleanup/receipt reconciliation.
            try { VpnRun.reserve(application, owner, exit) { true }; fail("Writer join prematurely released the transition") }
            catch (_: IllegalStateException) { }
            originalLease.close(); lease = null
            val next = VpnRun.reserve(application, owner, exit) { true }
            VpnRun.update(next, VpnStatus.Failed("Internet role failure"))
            assertEquals("Internet failures must not replace the exact mesh outcome",
                VpnStatus.Failed("Owned mesh route failed"), VpnRun.meshOutcome(owner))
            VpnRun.cancelUnstarted(next, "Owned admission fixture ended")
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            release.countDown()
            var cleanup: Throwable? = null
            for (action in listOf<() -> Unit>({ writer.join(6_000); check(!writer.isAlive) },
                { check(!writer.isAlive); slot.sessionClosed = true; VpnRun.joined(slot, writer) }, { lease?.close() })) {
                try { action() } catch (failure: Throwable) {
                    val previous = cleanup
                    if (previous == null) cleanup = failure else previous.addSuppressed(failure)
                }
            }
            cleanup?.let { failure -> primary?.addSuppressed(failure) ?: throw failure }
        }
        }
    }
}
