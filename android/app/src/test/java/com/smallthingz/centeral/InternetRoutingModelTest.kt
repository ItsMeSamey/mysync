package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import android.os.SystemClock
import androidx.lifecycle.ViewModelStore
import com.smallthingz.centeral.network.VpnAccess
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnSystemDnsOffer
import com.smallthingz.centeral.network.VpnSystemDnsReview
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.json.JSONArray
import org.json.JSONObject
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Actual retained model and real owned executor; only Provider/service boundaries are fixtures.
 * These tests never start the VPN service, touch JNI, or replace the model executor. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class InternetRoutingModelTest {
    @Test fun systemDnsReviewCannotBeRestampedForAReplacementProvider() = fixture { f ->
        f.reader.localDevice = "unchanged-local-device"
        f.refresh()
        val original = checkNotNull(f.model.state.value.choices).owner
        val dns = VpnSystemDnsReview("unchanged-local-device", "9", VpnSystemDnsOffer("100.103.0.53", 17))
        f.reader.provider = "provider-replacement"
        f.model.refresh()
        await { !f.model.state.value.loading && f.model.state.value.choices?.owner?.providerGeneration == "provider-replacement" }
        f.model.request(DEVICE, false, systemDns = dns, reviewedOwner = original)
        assertNull(f.model.state.value.consent)
        assertEquals("The connection service changed. Review the selected device again.", f.model.state.value.error)
        assertTrue(f.reader.validations.isEmpty())
        assertEquals(0, f.startAttempts.get())
    }

    @Test fun initialNotificationClaimSurvivesRecreationButNewModelCanNavigateWithoutStarting() {
        fixture { f ->
            assertTrue(f.model.claimInitialNavigation())
            f.model.selectInternet(true)
            val retained = f.store.get(MODEL_KEY) as InternetRoutingModel
            assertFalse(retained.claimInitialNavigation())
            retained.bind(BINDING)
            assertTrue(retained.internetSelected.value)
            assertNull(retained.state.value.consent)
            assertEquals(0, f.reader.loads.get())
            assertEquals(0, f.startAttempts.get())
        }
        fixture { f ->
            assertTrue(f.model.claimInitialNavigation())
            assertNull(f.model.state.value.consent)
            assertEquals(0, f.startAttempts.get())
        }
    }

    @Test fun deniedAndroidConsentNeverStartsOrRevalidatesForAdmission() = fixture { f ->
        val consent = f.consent()
        assertNotNull(f.model.claimConsent(consent.id))
        f.model.consentResult(consent.id, false)
        f.model.consentResult(consent.id, true)
        assertNull(f.model.state.value.consent)
        assertNotNull(f.model.state.value.error)
        assertTrue(f.started.isEmpty())
        assertEquals(0, f.startAttempts.get())
        assertEquals(1, f.reader.validations.size)
    }

    @Test fun duplicateAndWrongConsentResultsAdmitTheExactSelectedDeviceOnlyOnce() = fixture { f ->
        val consent = f.consent(privateNetwork = true)
        assertNotNull(f.model.claimConsent(consent.id))
        f.model.consentResult("unrelated-consent", true)
        assertEquals(consent, f.model.state.value.consent)
        f.model.consentResult(consent.id, true)
        f.model.consentResult(consent.id, true)
        await { !f.model.state.value.loading && f.started.size == 1 }
        assertEquals(listOf(consent), f.started.toList())
        assertEquals(DEVICE, f.started.single().device)
        assertEquals(VpnAccess.INTERNET_AND_PRIVATE_NETWORKS, f.started.single().access)
        assertEquals(listOf(consent, consent), f.reader.validations.toList())
    }

    @Test fun retainedModelClaimsPermissionOnlyOnceAcrossPresentationRecreation() = fixture { f ->
        val consent = f.consent()
        val firstPresentation = f.model
        assertEquals(consent, firstPresentation.claimConsent(consent.id))
        val recreatedPresentation = f.store.get(MODEL_KEY) as InternetRoutingModel
        recreatedPresentation.bind(BINDING)
        recreatedPresentation.refresh()
        assertNull(recreatedPresentation.claimConsent(consent.id))
        recreatedPresentation.consentResult(consent.id, true)
        await { !f.model.state.value.loading && f.started.size == 1 }
        assertEquals(VpnAccess.INTERNET_ONLY, f.started.single().access)
        assertEquals(1, f.reader.loads.get())
    }

    @Test fun accountOrEpochReplacementDuringPermissionDiscardsTheOldResult() {
        for (replacement in listOf(BuiltInTunnelBinding(ACCOUNT, 8), BuiltInTunnelBinding("c".repeat(64), 8))) {
            fixture { f ->
                val consent = f.consent()
                assertNotNull(f.model.claimConsent(consent.id))
                f.model.bind(replacement)
                f.model.consentResult(consent.id, true)
                assertEquals(replacement, f.model.state.value.binding)
                assertNull(f.model.state.value.consent)
                assertNull(f.model.state.value.choices)
                assertTrue(f.started.isEmpty())
                assertEquals(1, f.reader.validations.size)
            }
        }
    }

    @Test fun providerReplacementDuringPermissionFailsTheFinalOwnedReadWithoutStarting() = fixture { f ->
        val consent = f.consent()
        f.model.claimConsent(consent.id)
        f.reader.provider = "provider-replacement"
        f.model.consentResult(consent.id, true)
        await { !f.model.state.value.loading && f.model.state.value.error != null }
        assertTrue(f.started.isEmpty())
        assertEquals(0, f.startAttempts.get())
        assertEquals(2, f.reader.validations.size)
        assertTrue(f.reader.validations.all { it.owner.providerGeneration == "provider-original" })
        assertNull(f.model.state.value.consent)
    }

    @Test fun stopDuringHeldDeviceReadReturnsWithoutWaitingAndDiscardsStaleChoices() = fixture { f ->
        val held = f.gate()
        f.reader.beforeLoad = { held.enterAndWait() }
        f.model.bind(BINDING)
        f.model.refresh()
        held.awaitEntered()
        try {
            f.promptStop()
            assertEquals(1, f.stops.get())
            assertTrue(f.model.state.value.loading)
            assertFalse(f.model.state.value.autoLoad)
        } finally { held.release() }
        await { !f.model.state.value.loading }
        assertNull(f.model.state.value.choices)
        assertNull(f.model.state.value.consent)
        assertTrue(f.started.isEmpty())
    }

    @Test fun stopDuringFinalPermissionReadDiscardsTheRequestBeforeServiceAdmission() = fixture { f ->
        val consent = f.consent()
        f.model.claimConsent(consent.id)
        val held = f.gate()
        f.reader.beforeValidation = { held.enterAndWait() }
        f.model.consentResult(consent.id, true)
        held.awaitEntered()
        try { f.promptStop() } finally { held.release() }
        await { !f.model.state.value.loading }
        assertTrue(f.started.isEmpty())
        assertNull(f.model.state.value.consent)
        assertEquals(1, f.stops.get())
    }

    @Test fun stopDuringHeldStartDoesNotHoldTheModelMonitorAndInvalidatesAdmissionPredicate() = fixture { f ->
        val consent = f.consent()
        f.model.claimConsent(consent.id)
        val held = f.gate()
        f.beforeStart = { held.enterAndWait() }
        f.model.consentResult(consent.id, true)
        held.awaitEntered()
        try {
            f.promptStop()
            assertEquals(1, f.stops.get())
        } finally { held.release() }
        await { !f.model.state.value.loading }
        assertEquals(1, f.startAttempts.get())
        assertTrue(f.started.isEmpty())
    }

    @Test fun stopAfterRebindDuringHeldLoadClearsBusyStateWithoutPublishingOldChoices() = fixture { f ->
        val held = f.gate()
        f.reader.beforeLoad = { held.enterAndWait() }
        f.model.bind(BINDING)
        f.model.refresh()
        held.awaitEntered()
        val next = BuiltInTunnelBinding("c".repeat(64), 8)
        try {
            f.model.bind(next)
            f.promptStop()
            assertTrue(f.model.state.value.loading)
        } finally { held.release() }
        await { !f.model.state.value.loading }
        assertEquals(next, f.model.state.value.binding)
        assertNull(f.model.state.value.choices)
        assertNull(f.model.state.value.consent)
        assertTrue(f.started.isEmpty())
    }

    @Test fun clearingWhileStartIsHeldDoesNotReportWorkerTerminationOrPermitLateAdmission() = fixture { f ->
        val consent = f.consent()
        f.model.claimConsent(consent.id)
        val held = f.gate()
        f.beforeStart = { held.enterAndWait() }
        f.model.consentResult(consent.id, true)
        held.awaitEntered()
        try {
            f.promptClear()
            assertFalse(f.model.awaitControlClosure(1))
            assertTrue(checkNotNull(f.reader.worker.get()).isAlive)
        } finally { held.release() }
        f.joinWorker()
        assertTrue(f.started.isEmpty())
        assertNull(f.model.state.value.consent)
    }

    @Test fun clearingWithoutEverStartingTheExecutorCompletesNormally() = fixture { f ->
        f.clearAndJoin()
        assertTrue(f.model.awaitControlClosure(1))
        assertNull(f.reader.worker.get())
        assertTrue(f.started.isEmpty())
    }

    @Test fun pendingCleanupAndForeignDeviceSelectionCannotReachPermissionOrStart() = fixture { f ->
        f.cleanupPending = true
        f.refresh()
        f.model.request(DEVICE, false)
        assertNull(f.model.state.value.consent)
        assertTrue(f.reader.validations.isEmpty())
        f.cleanupPending = false
        f.refresh()
        f.model.request(DEVICE.copy(account = "d".repeat(64)), false)
        assertNull(f.model.state.value.consent)
        assertTrue(f.reader.validations.isEmpty())
        assertTrue(f.started.isEmpty())
    }

    @Test fun hostStatusWireBindsOriginalLocalIdentityAndNeverRenewsDelayedReports() {
        val owner = VpnOwner(ACCOUNT, 7, "provider-original")
        val choices = InternetChoices(owner, listOf(DEVICE), "original-local-device")
        val query = checkNotNull(InternetHostAvailabilityWire.request(choices, DEVICE))
        assertEquals("observe_vpn_host_availability", query.getString("operation"))
        assertEquals(ACCOUNT, query.getString("expected_account"))
        assertEquals("original-local-device", query.getString("expected_device"))
        assertEquals(DEVICE.account, query.getString("account")); assertEquals(DEVICE.device, query.getString("device"))
        assertNull(InternetHostAvailabilityWire.request(choices.copy(localDevice = null), DEVICE))
        val devices = JSONArray().put(JSONObject().put("id", "original-local-device").put("current", true).put("revoked", false))
        assertEquals("original-local-device", InternetHostAvailabilityWire.localDevice(devices))
        assertNull(InternetHostAvailabilityWire.localDevice(JSONArray().put(devices.getJSONObject(0)).put(devices.getJSONObject(0))))
        val metric = JSONObject().put("account_public_key", DEVICE.account).put("device_id", DEVICE.device).put("generation", 9)
        val metrics = JSONArray().put(metric)
        val data = JSONObject().put("generation", 9).put("availability", "Accepting").put("valid_for_millis", 2_000)
        val response = JSONObject().put("result", "vpn_host_availability").put("provider_generation", owner.providerGeneration).put("data", data)
        fun decode(now: Long = 1_100) = InternetHostAvailabilityWire.decode(response, metrics, choices, DEVICE, 1_000, now)
        val report = checkNotNull(decode())
        assertEquals(3_000L, report.expiresAtMillis)
        assertEquals(InternetHostAvailability.Accepting, report.current(2_999))
        assertEquals(InternetHostAvailability.Unknown, report.current(3_000))
        assertEquals(InternetHostAvailability.Unknown, report.current(999))
        assertNull(decode(3_000)) // A response arriving at expiry cannot refresh the lease.
        for (invalid in listOf(0L, 2_001L, Long.MAX_VALUE)) { data.put("valid_for_millis", invalid); assertNull(decode()) }
        data.put("valid_for_millis", 2_000).put("availability", "NotAccepting")
        assertEquals(InternetHostAvailability.NotAccepting, checkNotNull(decode()).current(1_100))
        data.put("availability", "FutureStatus")
        assertEquals(InternetHostAvailability.Unknown, checkNotNull(decode()).current(1_100))
        metric.put("generation", 10); assertNull(decode()); metric.put("generation", 9)
        metrics.put(metric); assertNull(decode()) // Duplicate observations are not current identity evidence.
        assertNull(InternetHostAvailabilityWire.decode(JSONObject(response.toString()).put("provider_generation", "replacement"),
            JSONArray().put(metric), choices, DEVICE, 1_000, 1_100))
        assertNull(InternetHostAvailabilityWire.decode(JSONObject().put("result", "error"), JSONArray(), choices, DEVICE, 1_000, 1_100))
    }

    @Test fun everyHostStatusKeepsManualConsentAndObservationCannotStartTheVpn() {
        for (status in InternetHostAvailability.entries) fixture { f ->
            f.reader.availability = status
            f.refresh(); f.model.selectHostObservation(DEVICE); f.model.refreshHostObservation()
            await { f.model.state.value.hostObservation != null }
            assertEquals(status, f.model.state.value.hostObservation?.availability)
            assertNull(f.model.state.value.consent); assertEquals(0, f.startAttempts.get())
            assertTrue(f.reader.validations.isEmpty())
            f.model.request(DEVICE, false)
            await { f.model.state.value.consent != null && !f.model.state.value.loading }
            assertEquals(DEVICE, f.model.state.value.consent?.device)
            assertEquals(1, f.reader.validations.size)
            assertEquals(0, f.startAttempts.get()) // Advisory never substitutes Android consent.
        }
    }

    @Test fun heldHostReportsAreDiscardedAfterSelectionAccountStopOrClearing() {
        for (change in listOf("selection", "account", "stop", "clear")) fixture { f ->
            f.refresh()
            val held = f.gate(); f.reader.beforeObservation = { held.enterAndWait() }
            f.model.selectHostObservation(DEVICE); f.model.refreshHostObservation(); held.awaitEntered()
            try {
                when (change) {
                    "selection" -> f.model.selectHostObservation(DEVICE.copy(device = "other-device"))
                    "account" -> f.model.bind(BuiltInTunnelBinding("c".repeat(64), 8))
                    "stop" -> f.promptStop()
                    else -> { f.promptClear(); assertFalse(f.model.awaitControlClosure(1)) }
                }
                assertNull(f.model.state.value.hostObservation)
                if (change != "clear") f.model.refresh() // Owned serial barrier after the held observation.
            } finally { held.release() }
            if (change == "clear") f.joinWorker()
            else await { f.reader.loads.get() == 2 && !f.model.state.value.loading }
            assertNull(f.model.state.value.hostObservation); assertNull(f.model.state.value.consent)
            assertEquals(0, f.startAttempts.get())
        }
    }

    @Test fun failedHostObservationClearsItsPriorReportWithoutBlockingManualReview() = fixture { f ->
        f.refresh(); f.model.selectHostObservation(DEVICE); f.model.refreshHostObservation()
        await { f.model.state.value.hostObservation != null }
        val held = f.gate()
        f.reader.beforeObservation = { held.enterAndWait(); error("Unsupported or unavailable advisory status") }
        await { f.model.refreshHostObservation() }; held.awaitEntered()
        f.model.request(DEVICE, false) // Queued behind the observation; the advisory must not own consent.
        held.release()
        await { f.model.state.value.consent != null && !f.model.state.value.loading }
        assertNull(f.model.state.value.hostObservation); assertNull(f.model.state.value.error)
        assertEquals(0, f.startAttempts.get())
    }

    private class Gate {
        private val entered = CountDownLatch(1)
        private val released = CountDownLatch(1)
        fun enterAndWait() {
            entered.countDown()
            check(released.await(10, TimeUnit.SECONDS)) { "Test did not release its owned worker" }
        }
        fun awaitEntered() { assertTrue("Owned worker did not enter the test boundary", entered.await(10, TimeUnit.SECONDS)) }
        fun release() = released.countDown()
    }

    private class Reader : InternetDeviceReader {
        val loads = AtomicInteger()
        val validations = CopyOnWriteArrayList<InternetStart>()
        val worker = AtomicReference<Thread?>()
        @Volatile var provider = "provider-original"
        @Volatile var localDevice: String? = null
        @Volatile var beforeLoad: (() -> Unit)? = null
        @Volatile var beforeValidation: (() -> Unit)? = null
        @Volatile var beforeObservation: (() -> Unit)? = null
        @Volatile var availability = InternetHostAvailability.Accepting
        private fun entered() {
            assertNotEquals(Looper.getMainLooper().thread, Thread.currentThread())
            val previous = worker.get()
            if (previous == null) worker.compareAndSet(null, Thread.currentThread())
            else assertSame("Reads must use the same real serial worker", previous, Thread.currentThread())
        }
        override fun load(binding: BuiltInTunnelBinding): InternetChoices {
            entered()
            loads.incrementAndGet()
            beforeLoad?.invoke()
            return InternetChoices(VpnOwner(binding.accountId, binding.accountGeneration, provider), listOf(DEVICE), localDevice)
        }
        override fun revalidate(start: InternetStart) {
            entered()
            validations += start
            beforeValidation?.invoke()
            check(start.owner.providerGeneration == provider) { "Provider changed" }
            check(start.device == DEVICE) { "Device changed" }
        }
        override fun observeHost(choices: InternetChoices, device: InternetDevice): InternetHostObservation {
            entered()
            val started = SystemClock.elapsedRealtime()
            beforeObservation?.invoke()
            return InternetHostObservation(choices.owner, device, "9", availability, started, started + 2_000)
        }
    }

    private class Fixture : AutoCloseable {
        val reader = Reader()
        val started = CopyOnWriteArrayList<InternetStart>()
        val startAttempts = AtomicInteger()
        val stops = AtomicInteger()
        @Volatile var cleanupPending = false
        @Volatile var beforeStart: (() -> Unit)? = null
        val store = ViewModelStore()
        private val gates = mutableListOf<Gate>()
        private val callers = mutableListOf<Thread>()
        private var cleared = false
        val model = InternetRoutingModel(RuntimeEnvironment.getApplication(), reader,
            start = { request, stillRequested ->
                startAttempts.incrementAndGet()
                beforeStart?.invoke()
                // Mirrors the service admission boundary, not VPN packet/session implementation.
                if (stillRequested()) started += request
            },
            pendingCleanup = { cleanupPending },
            stopRequest = { stops.incrementAndGet(); Unit },
        ).also { store.put(MODEL_KEY, it) }

        fun gate() = Gate().also { gates += it }
        fun refresh() {
            model.bind(BINDING)
            model.refresh()
            await { !model.state.value.loading && model.state.value.choices != null }
        }
        fun consent(privateNetwork: Boolean = false): InternetStart {
            refresh()
            model.request(DEVICE, privateNetwork)
            await { !model.state.value.loading && model.state.value.consent != null }
            return checkNotNull(model.state.value.consent)
        }
        private fun prompt(action: () -> Unit) {
            val completed = CountDownLatch(1)
            val failure = AtomicReference<Throwable?>()
            val caller = Thread({
                try { action() } catch (problem: Throwable) { failure.set(problem) }
                finally { completed.countDown() }
            }, "Internet-model-lifecycle-test-caller")
            callers += caller
            caller.start()
            assertTrue("Lifecycle call waited on an entered Provider/service operation", completed.await(2, TimeUnit.SECONDS))
            failure.get()?.let { throw AssertionError("Lifecycle call failed", it) }
        }
        fun promptStop() = prompt { model.stop() }
        fun promptClear() = prompt { store.clear(); cleared = true }
        fun clearAndJoin() {
            if (!cleared) { store.clear(); cleared = true }
            joinWorker()
        }
        fun joinWorker() {
            assertTrue("Model must join its owned worker after clearing", model.awaitControlClosure(10_000))
            reader.worker.get()?.let { worker ->
                worker.join(TimeUnit.SECONDS.toMillis(10))
                assertFalse("The actual model worker must finish normally", worker.isAlive)
            }
        }
        override fun close() {
            gates.forEach(Gate::release)
            callers.forEach { it.join(TimeUnit.SECONDS.toMillis(10)); assertFalse(it.isAlive) }
            clearAndJoin()
        }
    }

    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    companion object {
        private const val MODEL_KEY = "internet-routing-test"
        private val ACCOUNT = "a".repeat(64)
        private val BINDING = BuiltInTunnelBinding(ACCOUNT, 7)
        private val DEVICE = InternetDevice("b".repeat(64), "desktop-opaque-device", "Desktop", "Connected account")
        private fun await(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!predicate()) {
                check(System.nanoTime() < deadline) { "Model did not reach the expected state" }
                Thread.sleep(5)
            }
        }
    }
}
