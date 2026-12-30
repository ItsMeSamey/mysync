package com.smallthingz.centeral

import android.app.Application
import android.os.SystemClock
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Uses the actual model and its owned serial executor; only local Provider reads are fixtures. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class DeviceLiveStatusModelTest {
    @Test fun exactOwnAccountAndOpaqueDeviceMatchDetermineEachRoute() {
        val metrics = response("provider-one",
            row("b".repeat(64), "Device-A", "relayed"),
            row(ACCOUNT, "Device-A", "direct").put("remote_endpoint", "192.168.1.2:4242"),
            row(ACCOUNT, "Device-B", "relayed"),
            row(ACCOUNT, "Device-C", "unknown"),
        )
        val sample = decodeDeviceLiveSample(BINDING, "provider-one", metrics)
        val state = DeviceLiveStatusState(BINDING, sample, requestStartedMillis = SystemClock.elapsedRealtime())
        assertEquals("Connected · Direct", state.connectionStatus(ACCOUNT, "Device-A"))
        assertEquals("Connected · Via relay", state.connectionStatus(ACCOUNT, "Device-B"))
        assertEquals("Connected · Path unknown", state.connectionStatus(ACCOUNT, "Device-C"))
        assertNull(state.connectionStatus("b".repeat(64), "Device-A"))
        assertNull(state.connectionStatus(ACCOUNT, "device-a"))
        assertNull(state.connectionStatus(ACCOUNT, "missing-device"))
        assertEquals(3, sample.routes.size)
    }

    @Test fun inventoryRequiresExactCurrentGenerationAndNeverDerivesFromRoute() {
        fun inventory(device: String, generation: Int, status: String, account: String = ACCOUNT) =
            row(account, device, "direct").put("generation", generation).put("resource_inventory_status", status)
        val sample = decodeDeviceLiveSample(BINDING, "provider-one", response("provider-one",
            inventory("old", 8, "incompatible"), inventory("current", 9, "current"),
            inventory("wait", 10, "waiting_hello"), inventory("deferred", 11, "deferred"),
            inventory("other", 12, "incompatible", "b".repeat(64)),
            inventory("stale", 13, "incompatible"), inventory("stale", 14, "current"),
            inventory("conflict", 15, "incompatible"), inventory("conflict", 15, "current"),
            inventory("missing", 16, "incompatible"), row(ACCOUNT, "missing", "direct"),
            inventory("unknown", 17, "synced"), inventory("zero", 0, "current"),
            row(ACCOUNT, "legacy", "direct")))
        val state = DeviceLiveStatusState(BINDING, sample, requestStartedMillis = 100)
        assertEquals(ResourceInventoryStatus.Incompatible, state.inventoryStatus(ACCOUNT, "old", 100))
        assertEquals(ResourceInventoryStatus.Current, state.inventoryStatus(ACCOUNT, "current", 100))
        assertEquals(ResourceInventoryStatus.WaitingHello, state.inventoryStatus(ACCOUNT, "wait", 100))
        assertEquals(ResourceInventoryStatus.Deferred, state.inventoryStatus(ACCOUNT, "deferred", 100))
        for (device in listOf("other", "stale", "conflict", "missing", "unknown", "zero", "legacy"))
            assertNull(device, state.inventoryStatus(ACCOUNT, device, 100))
        assertEquals("Connected · Direct", state.connectionStatus(ACCOUNT, "legacy", 100))
        assertNull(state.inventoryStatus(ACCOUNT, "old", 6_101))
        assertNull(state.copy(binding = BuiltInTunnelBinding(ACCOUNT, 8)).inventoryStatus(ACCOUNT, "old", 100))
        assertNull(state.copy(failed = true).inventoryStatus(ACCOUNT, "old", 100))
    }

    @Test fun providerTurnoverMalformedRepliesAndDuplicateRouteProjection() {
        assertTrue(runCatching {
            decodeDeviceLiveSample(BINDING, "provider-one", response("provider-two", row(ACCOUNT, "Device-A", "direct")))
        }.isFailure)
        val merged = decodeDeviceLiveSample(BINDING, "provider-one", response("provider-one",
            row(ACCOUNT, "Device-A", "direct"), row(ACCOUNT.uppercase(), "Device-A", "direct"),
            row(ACCOUNT, "Device-B", "direct"), row(ACCOUNT, "Device-B", "relayed"),
            row(ACCOUNT, "Device-B", "direct")))
        assertEquals(DeviceLiveRoute.Direct, merged.routes["Device-A"])
        assertEquals(DeviceLiveRoute.Unknown, merged.routes["Device-B"])
        assertEquals(2, merged.routes.size)
        assertTrue(runCatching {
            decodeDeviceLiveSample(BINDING, "provider-one", response("provider-one", row(ACCOUNT, "Device-A", "not-a-route")))
        }.isFailure)
        assertTrue(runCatching {
            decodeDeviceLiveSample(BINDING, "provider-one", JSONObject().put("result", "error"))
        }.isFailure)
    }

    @Test fun localAddressRequiresMatchingSelectedEndpointAcrossAllDirectRecords() {
        val endpoint = "192.0.2.3:4242"
        fun selected(device: String, route: String = "direct") = row(ACCOUNT, device, route)
            .put("remote_endpoint", endpoint)
            .put("selected_local_candidate", JSONObject().put("endpoint", endpoint))
        val metrics = response("provider-one",
            selected("local"), selected("local"),
            selected("mixed"), row(ACCOUNT, "mixed", "direct"), selected("mixed"),
            selected("mismatch").put("remote_endpoint", "192.0.2.4:4242"),
            selected("relay", "relayed"),
            selected("conflict"), selected("conflict", "relayed"), selected("conflict"),
        )
        val sample = decodeDeviceLiveSample(BINDING, "provider-one", metrics)
        val state = DeviceLiveStatusState(BINDING, sample, requestStartedMillis = 100)
        assertEquals("Connected · Direct · local address", state.connectionStatus(ACCOUNT, "local", 100))
        assertEquals("Connected · Direct", state.connectionStatus(ACCOUNT, "mixed", 100))
        assertEquals("Connected · Direct", state.connectionStatus(ACCOUNT, "mismatch", 100))
        assertEquals("Connected · Via relay", state.connectionStatus(ACCOUNT, "relay", 100))
        assertEquals("Connected · Path unknown", state.connectionStatus(ACCOUNT, "conflict", 100))
        assertNull(state.connectionStatus(ACCOUNT, "local", 6_101))
    }

    @Test fun successfulNoMatchAndFailureAreDistinctAndNeverRetainPreviousPositive() = fixture { f ->
        f.refresh()
        assertEquals("Connected · Direct", f.model.state.value.connectionStatus(ACCOUNT, "Device-A"))
        f.reader.action = { binding, _ -> DeviceLiveSample(binding, "provider-one", emptyMap()) }
        f.refresh()
        val empty = f.model.state.value
        assertNotNull(empty.sample)
        assertFalse(empty.failed)
        assertNull(empty.sectionStatus)
        assertNull(empty.connectionStatus(ACCOUNT, "Device-A"))
        f.reader.action = { binding, _ -> DeviceLiveSample(binding, "provider-one", mapOf("Device-A" to DeviceLiveRoute.Direct)) }
        f.refresh()
        val retainedStart = f.model.state.value.requestStartedMillis
        val gate = f.gate()
        f.reader.action = { _, _ ->
            gate.enterAndWait()
            error("Owned fixture read failed")
        }
        f.model.refresh()
        gate.awaitEntered()
        assertTrue(f.model.state.value.loading)
        assertEquals(retainedStart, f.model.state.value.requestStartedMillis)
        assertEquals("Connected · Direct", f.model.state.value.connectionStatus(ACCOUNT, "Device-A"))
        assertNull(f.model.state.value.sectionStatus)
        gate.release()
        await { !f.model.state.value.loading }
        val failed = f.model.state.value
        assertTrue(failed.failed)
        assertNull(failed.sample)
        assertNull(failed.connectionStatus(ACCOUNT, "Device-A"))
        assertEquals("Connection status unavailable", failed.sectionStatus)
    }

    @Test fun foregroundLossAndReturnRejectLateOriginalReplyEvenForTheSameBinding() = fixture { f ->
        f.refresh()
        val gate = f.gate()
        val stillCurrent = AtomicReference<Boolean?>()
        f.reader.action = { binding, current ->
            gate.enterAndWait()
            stillCurrent.set(current())
            DeviceLiveSample(binding, "old-provider", mapOf("Device-A" to DeviceLiveRoute.Relayed))
        }
        f.model.refresh()
        gate.awaitEntered()
        assertTrue(f.model.state.value.loading)
        assertEquals("Connected · Direct", f.model.state.value.connectionStatus(ACCOUNT, "Device-A"))
        assertNull(f.model.state.value.sectionStatus)
        f.model.bind(null)
        assertNull(f.model.state.value.sample)
        f.model.bind(BINDING)
        gate.release()
        await { !f.model.state.value.loading }
        assertEquals(false, stillCurrent.get())
        assertNull(f.model.state.value.sample)
        assertFalse(f.model.state.value.failed)
        f.reader.action = { binding, _ -> DeviceLiveSample(binding, "new-provider", mapOf("Device-A" to DeviceLiveRoute.Unknown)) }
        f.refresh()
        assertEquals("new-provider", f.model.state.value.sample?.providerGeneration)
        assertEquals("Connected · Path unknown", f.model.state.value.connectionStatus(ACCOUNT, "Device-A"))
    }

    @Test fun accountGenerationReplacementRejectsOldCompletionAndWrongReturnedOwner() = fixture { f ->
        val gate = f.gate()
        f.reader.action = { binding, _ ->
            gate.enterAndWait()
            DeviceLiveSample(binding, "old-provider", mapOf("Device-A" to DeviceLiveRoute.Direct))
        }
        f.model.refresh()
        gate.awaitEntered()
        val replacement = BuiltInTunnelBinding(ACCOUNT, BINDING.accountGeneration + 1)
        f.model.bind(replacement)
        gate.release()
        await { !f.model.state.value.loading }
        assertEquals(replacement, f.model.state.value.binding)
        assertNull(f.model.state.value.sample)
        f.reader.action = { _, _ -> DeviceLiveSample(BINDING, "old-provider", mapOf("Device-A" to DeviceLiveRoute.Direct)) }
        f.refresh()
        assertTrue(f.model.state.value.failed)
        assertNull(f.model.state.value.sample)
        f.reader.action = { binding, _ -> DeviceLiveSample(binding, "replacement-provider", emptyMap()) }
        f.refresh()
        assertEquals(replacement, f.model.state.value.sample?.binding)
        assertFalse(f.model.state.value.failed)
    }

    @Test fun closingDuringReadKeepsActualWorkerOwnedUntilReadFinishesWithoutPublishing() = fixture { f ->
        val gate = f.gate()
        val currentAfterClose = AtomicReference<Boolean?>()
        f.reader.action = { binding, current ->
            gate.enterAndWait()
            currentAfterClose.set(current())
            DeviceLiveSample(binding, "provider-one", mapOf("Device-A" to DeviceLiveRoute.Direct))
        }
        f.model.refresh()
        gate.awaitEntered()
        f.model.close()
        assertFalse(f.model.awaitClosure(1))
        assertNull(f.model.state.value.sample)
        gate.release()
        assertTrue(f.model.awaitClosure(10_000))
        assertEquals(false, currentAfterClose.get())
        assertNull(f.model.state.value.sample)
        assertNull(f.model.state.value.binding)
    }

    @Test fun delayedSameOwnerReplyCannotBecomeFreshAndDoesNotCancelEnteredReader() {
        val clock = AtomicLong(100)
        Fixture(clock::get).use { f ->
            val gate = f.gate()
            val stillCurrent = AtomicReference<Boolean?>()
            f.reader.action = { binding, current ->
                gate.enterAndWait()
                stillCurrent.set(current())
                DeviceLiveSample(binding, "provider-one", mapOf("Device-A" to DeviceLiveRoute.Direct))
            }
            f.model.refresh()
            gate.awaitEntered()
            clock.set(6_101)
            f.model.expire()
            assertTrue(f.model.state.value.loading)
            gate.release()
            await { !f.model.state.value.loading }
            assertEquals(true, stillCurrent.get())
            assertTrue(f.model.state.value.failed)
            assertNull(f.model.state.value.sample)
            assertNull(f.model.state.value.connectionStatus(ACCOUNT, "Device-A", clock.get()))
        }
    }

    @Test fun presentationExpiresFromRequestStartEvenWithoutAnotherRefresh() {
        val clock = AtomicLong(100)
        Fixture(clock::get).use { f ->
            f.refresh()
            val sample = f.model.state.value
            assertEquals("Connected · Direct", sample.connectionStatus(ACCOUNT, "Device-A", 6_100))
            assertNull(sample.connectionStatus(ACCOUNT, "Device-A", 6_101))
            assertNull(sample.connectionStatus(ACCOUNT, "Device-A", 99))
            clock.set(6_101)
            f.model.expire()
            assertTrue(f.model.state.value.failed)
            assertNull(f.model.state.value.sample)
            assertEquals(1, f.reader.calls.get())
            f.refresh()
            val gate = f.gate()
            f.reader.action = { binding, _ ->
                gate.enterAndWait()
                DeviceLiveSample(binding, "provider-one", mapOf("Device-A" to DeviceLiveRoute.Direct))
            }
            f.model.refresh()
            gate.awaitEntered()
            clock.set(12_102)
            f.model.expire()
            assertTrue(f.model.state.value.loading)
            assertNull(f.model.state.value.sample)
            assertEquals("Checking connections…", f.model.state.value.sectionStatus)
            val entered = f.reader.calls.get()
            f.model.refresh()
            assertEquals(entered, f.reader.calls.get())
            gate.release()
            await { !f.model.state.value.loading }
            assertTrue(f.model.state.value.failed)
        }
    }

    private class Gate {
        private val entered = CountDownLatch(1)
        private val released = CountDownLatch(1)
        fun enterAndWait() {
            entered.countDown()
            check(released.await(10, TimeUnit.SECONDS)) { "Owned reader was not released" }
        }
        fun awaitEntered() { assertTrue(entered.await(10, TimeUnit.SECONDS)) }
        fun release() = released.countDown()
    }

    private class Reader : DeviceLiveStatusReader {
        val calls = AtomicInteger()
        val worker = AtomicReference<Thread?>()
        @Volatile var action: (BuiltInTunnelBinding, () -> Boolean) -> DeviceLiveSample = { binding, _ ->
            DeviceLiveSample(binding, "provider-one", mapOf("Device-A" to DeviceLiveRoute.Direct))
        }
        override fun load(binding: BuiltInTunnelBinding, stillCurrent: () -> Boolean): DeviceLiveSample {
            val current = Thread.currentThread()
            val previous = worker.get()
            if (previous == null) worker.compareAndSet(null, current) else assertSame(previous, current)
            calls.incrementAndGet()
            return action(binding, stillCurrent)
        }
    }

    private class Fixture(clock: () -> Long = SystemClock::elapsedRealtime) : AutoCloseable {
        val reader = Reader()
        val model = DeviceLiveStatusModel(reader, clock).also { it.bind(BINDING) }
        private val gates = mutableListOf<Gate>()
        fun gate() = Gate().also { gates += it }
        fun refresh() {
            val before = reader.calls.get()
            model.refresh()
            await { reader.calls.get() > before && !model.state.value.loading }
        }
        override fun close() {
            gates.forEach(Gate::release)
            model.close()
            assertTrue("Actual owned status worker did not join", model.awaitClosure(10_000))
            reader.worker.get()?.let { assertFalse(it.isAlive) }
        }
    }

    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }

    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val BINDING = BuiltInTunnelBinding(ACCOUNT, 7)
        private fun row(account: String, device: String, route: String): JSONObject = JSONObject()
            .put("account_public_key", account).put("device_id", device).put("route", route)
        private fun response(generation: String, vararg rows: JSONObject): JSONObject = JSONObject()
            .put("result", "connection_metrics").put("provider_generation", generation)
            .put("data", JSONArray().also { values -> rows.forEach(values::put) })
        private fun await(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!predicate()) {
                check(System.nanoTime() < deadline) { "Device status model did not settle" }
                Thread.sleep(5)
            }
        }
    }
}
