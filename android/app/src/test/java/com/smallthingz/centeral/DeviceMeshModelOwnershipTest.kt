package com.smallthingz.centeral

import android.app.Application
import androidx.lifecycle.ViewModelStore
import com.smallthingz.centeral.network.VpnOwner
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** UI queue and data projection only. No synthetic grant or successful JNI/native operation. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, application = Application::class, sdk = [35])
class DeviceMeshModelOwnershipTest {
    private fun observations(ids: List<String>, phase: String): org.json.JSONObject = org.json.JSONObject()
        .put("observations_atomic", false).put("native_ready", false)
        .put("devices", org.json.JSONArray(ids.map { org.json.JSONObject().put("device", it)
            .put("phase", phase).put("native_ready", false).put("error", org.json.JSONObject.NULL) }))

    @Test fun selectedSetKeepsMissingPeerAndRejectsEditsUntilOriginalDisconnect() {
        val queue = Executors.newSingleThreadExecutor()
        val model = DeviceMeshModel(RuntimeEnvironment.getApplication(), queue)
        val store = ViewModelStore().also { it.put("mesh", model) }
        val binding = BuiltInTunnelBinding("a".repeat(64), 1)
        val a = MeshDeviceUi("b".repeat(64), "Same name", "Linux")
        val b = MeshDeviceUi("c".repeat(64), "Same name", "Android")
        var primary: Throwable? = null
        try {
            model.bind(binding); model.updateDevices(binding, listOf(b, a))
            model.select(b.id, true); model.select(a.id, true)
            assertEquals(listOf(a.id, b.id), model.state.value.selected)
            model.updateDevices(binding, listOf(a))
            assertEquals("A missing device cannot silently shrink an authorized set", listOf(a.id, b.id), model.state.value.selected)
            assertTrue(model.reviewSelected())
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertTrue(model.state.value.error!!.contains("no longer available"))
            assertFalse("Rejection occurred before opening a Provider owner", model.state.value.hasOriginalOwner)
            model.updateDevices(binding, listOf(a, b))
            val impact = meshReview(org.json.JSONObject().put("review", "observed-review")
                .put("devices", org.json.JSONArray(listOf(b.id))).put("stops_devices", org.json.JSONArray(listOf(a.id))), listOf(b), listOf(a, b))
            assertTrue(model.execute { epoch -> model.reviewed(epoch, impact) })
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertTrue(model.state.value.selectionLocked); assertTrue(model.state.value.cleanupRequired)
            assertTrue(model.state.value.reviewNeedsDisconnect)
            assertFalse("Disclosure does not invent a disconnect request", model.state.value.disconnectRequested)
            // The real cancel projection removes only its disclosure, never the old operation.
            assertTrue(model.execute { epoch -> model.cancelledReview(epoch) })
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertFalse(model.state.value.canEditSelection)
            assertFalse("Cancelling a review does not attempt to disconnect healthy peers", model.state.value.disconnectRequested)
            assertTrue(model.state.value.reviewNeedsDisconnect)
            assertTrue(model.execute { epoch -> model.publish(epoch) { it.copy(devices = listOf(a),
                hasOriginalOwner = true, phase = "negotiated_no_native", selectionLocked = true) } })
            queue.submit { }.get(5, TimeUnit.SECONDS)
            model.select(b.id, false)
            assertEquals(listOf(a.id, b.id), model.state.value.selected)
            assertFalse(model.state.value.canEditSelection)
            assertTrue(model.reviewSelected())
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertTrue(model.state.value.error!!.contains("Disconnect all devices"))
            assertEquals(listOf(a), model.state.value.devices)
            assertTrue(model.state.value.cleanupRequired)
            model.bind(BuiltInTunnelBinding("d".repeat(64), 2))
            assertTrue(model.state.value.selected.isEmpty())
            assertEquals("Changing accounts retains original cleanup identity", listOf(a), model.state.value.devices)
            assertTrue(model.state.value.selectionLocked)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            store.clear()
            try { assertTrue(queue.awaitTermination(5, TimeUnit.SECONDS)) }
            catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun incompleteOrOversizeReplyRetainsWholeSetAndCannotRemintConsent() {
        for (oversize in listOf(false, true)) {
            val queue = Executors.newSingleThreadExecutor()
            val model = DeviceMeshModel(RuntimeEnvironment.getApplication(), queue)
            val store = ViewModelStore().also { it.put("mesh", model) }
            val devices = listOf(MeshDeviceUi("b".repeat(64), "One"), MeshDeviceUi("c".repeat(64), "Two"))
            var primary: Throwable? = null
            try {
                model.bind(BuiltInTunnelBinding("a".repeat(64), 1))
                assertTrue(model.execute { epoch ->
                    model.publish(epoch) { it.copy(devices = devices, selectionLocked = true, hasOriginalOwner = true, phase = "enrolling") }
                    org.robolectric.util.ReflectionHelpers.setField(model, "requestedStart", true)
                    // Exercise the real retained executor failure path. This is a UI receipt
                    // projection, not a synthetic JNI success or native enrollment.
                    if (oversize) error("Mesh reply exceeds limit; query original state")
                    model.snapshot(epoch, observations(listOf(devices.first().id), "negotiated_no_native"))
                })
                queue.submit { }.get(5, TimeUnit.SECONDS)
                val original = model.state.value.localCleanupError
                assertNotNull(original); assertTrue(model.state.value.cleanupRequired)
                assertEquals(devices, model.state.value.devices); assertNull(model.state.value.consent)
                assertFalse(org.robolectric.util.ReflectionHelpers.getField<Boolean>(model, "requestedStart"))
                assertTrue(model.execute { epoch -> model.snapshot(epoch, observations(devices.map { it.id }, "negotiated_no_native")) })
                queue.submit { }.get(5, TimeUnit.SECONDS)
                assertEquals(original, model.state.value.localCleanupError)
                assertNull("Later observations cannot replace an uncertain operation", model.state.value.consent)
                assertEquals(devices, model.state.value.devices)
                assertFalse(model.state.value.canEditSelection)
                val receipt = org.json.JSONObject().put("review", "original-reviewed-set")
                    .put("devices", org.json.JSONArray(devices.map { it.id })).put("stops_devices", org.json.JSONArray())
                val reviewed = meshReview(receipt, devices, devices)
                assertTrue(model.execute { epoch -> model.publish(epoch) { it.copy(review = reviewed, phase = "review") } })
                queue.submit { }.get(5, TimeUnit.SECONDS)
                assertTrue("A reconciled review cannot bypass sticky original disconnect debt", model.state.value.reviewNeedsDisconnect)
                assertEquals(original, model.state.value.localCleanupError)
            } catch (failure: Throwable) { primary = failure; throw failure }
            finally {
                store.clear()
                try { assertTrue(queue.awaitTermination(5, TimeUnit.SECONDS)) }
                catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
            }
        }
    }

    @Test fun busyConsentCompletionConsumesStartIntentAndKeepsCleanupReachable() {
        val queue = Executors.newSingleThreadExecutor()
        val model = DeviceMeshModel(RuntimeEnvironment.getApplication(), queue)
        val store = ViewModelStore().also { it.put("mesh", model) }
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        var primary: Throwable? = null
        try {
            model.bind(BuiltInTunnelBinding("a".repeat(64), 1))
            model.execute { epoch ->
                // Seed only the UI state reached after a negotiated session. No native owner or grant.
                org.robolectric.util.ReflectionHelpers.setField(model, "requestedStart", true)
                val devices = listOf(MeshDeviceUi("b".repeat(64), "Device B"), MeshDeviceUi("c".repeat(64), "Device C"))
                model.publish(epoch) { it.copy(hasOriginalOwner = true, devices = devices, selectionLocked = true, phase = "enrolling") }
                val mixed = observations(devices.map { it.id }, "negotiated_no_native")
                mixed.getJSONArray("devices").getJSONObject(1).put("phase", "waiting_session")
                model.snapshot(epoch, mixed)
                assertNull("One ready peer cannot authorize the complete set", model.state.value.consent)
                model.snapshot(epoch, observations(devices.map { it.id }, "negotiated_no_native"))
            }
            queue.submit { }.get(5, TimeUnit.SECONDS)
            val offered = checkNotNull(model.state.value.consent)
            assertEquals(listOf("b".repeat(64), "c".repeat(64)), offered.devices)
            assertEquals(offered, model.claimConsent(offered.id))
            assertTrue(model.execute { entered.countDown(); check(release.await(5, TimeUnit.SECONDS)) })
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            model.consentResult(offered.id, true)
            assertNull(model.state.value.consent)
            assertEquals("cleanup_pending", model.state.value.phase)
            assertTrue(model.state.value.cleanupRequired)
            assertTrue(model.state.value.error!!.contains("Authorization returned"))
            assertFalse(org.robolectric.util.ReflectionHelpers.getField<Boolean>(model, "requestedStart"))
            assertNull(model.claimConsent(offered.id))
            release.countDown(); queue.submit { }.get(5, TimeUnit.SECONDS)
            assertFalse(model.state.value.busy)
            assertTrue(model.state.value.cleanupRequired)
            assertNull(model.state.value.consent)
            val localFailure = model.state.value.error
            assertTrue(model.execute { epoch ->
                model.snapshot(epoch, observations(listOf("b".repeat(64), "c".repeat(64)), "negotiated_no_native"))
            })
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertEquals("A passive native observation cannot erase local recovery", localFailure, model.state.value.error)
            assertEquals(localFailure, model.state.value.localCleanupError)
            assertTrue(model.state.value.cleanupRequired)
            assertNull("Observation cannot remint the consumed authorization", model.state.value.consent)
            assertTrue(model.execute { epoch -> model.snapshot(epoch, observations(listOf("b".repeat(64), "c".repeat(64)), "closed")) })
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertEquals("Passive Closed is not an original-owner cleanup receipt", "cleanup_pending", model.state.value.phase)
            assertEquals(localFailure, model.state.value.localCleanupError)
            assertTrue(model.state.value.cleanupRequired)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            release.countDown(); store.clear()
            try { assertTrue("Original executor is actually joined", queue.awaitTermination(5, TimeUnit.SECONDS)) }
            catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun subnetObservationsCannotRemintConsentOrReplaceOriginalConnection() {
        val queue = Executors.newSingleThreadExecutor()
        val model = DeviceMeshModel(RuntimeEnvironment.getApplication(), queue)
        val store = ViewModelStore().also { it.put("mesh", model) }
        val owner = VpnOwner("a".repeat(64), 1, "original-provider")
        val device = MeshDeviceUi("b".repeat(64), "Other device")
        val expectation = com.smallthingz.centeral.network.SubnetPacketExpectation(owner.account, "c".repeat(64), device.id,
            "instance", "10.22.0.0/24", 2, 3, 10000)
        fun connection(id: String = "d".repeat(32)) = org.json.JSONObject().put("connection", id)
            .put("device", device.id).put("prefix", expectation.prefix).put("grant_revision", 2L)
            .put("publication_revision", 3L).put("expires_at_ms", 10000L).put("phase", "awaiting_consent")
            .put("whole_joined", false).put("confirmation_uncertain", false).put("native_ready", false)
            .put("operation_error", org.json.JSONObject.NULL).put("cleanup_error", org.json.JSONObject.NULL)
        var primary: Throwable? = null
        try {
            model.bind(BuiltInTunnelBinding(owner.account, 1))
            model.execute { epoch ->
                model.retainUiOwner(MeshUiOwner(owner, false))
                model.publish(epoch) { it.copy(subnet = SubnetUiState(device), hasOriginalOwner = true) }
                // Data projection only: a restored prepared receipt is not a fresh Start intent.
                model.subnetResult(epoch, "subnet_confirm_connect", connection())
            }
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertNull(model.state.value.consent)
            assertTrue(model.state.value.selectionLocked)
            model.execute { epoch ->
                model.publish(epoch) { it.copy(subnet = it.subnet?.copy(expectation = expectation)) }
                org.robolectric.util.ReflectionHelpers.setField(model, "requestedStart", true)
                model.subnetResult(epoch, "subnet_confirm_connect", connection())
            }
            queue.submit { }.get(5, TimeUnit.SECONDS)
            val consent = checkNotNull(model.state.value.consent)
            assertEquals("d".repeat(32), consent.subnetConnection)
            assertEquals(consent, model.claimConsent(consent.id))
            model.execute { epoch -> model.subnetResult(epoch, "subnet_confirm_connect", connection("e".repeat(32))) }
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertTrue(model.state.value.cleanupRequired)
            assertEquals("d".repeat(32), model.state.value.subnet?.connection?.id)
            assertNull(model.state.value.consent)
            assertFalse(org.robolectric.util.ReflectionHelpers.getField<Boolean>(model, "requestedStart"))
            model.execute { epoch -> model.subnetResult(epoch, "subnet_confirm_connect", connection()) }
            queue.submit { }.get(5, TimeUnit.SECONDS)
            assertNull("A later observation cannot replace the consumed consent", model.state.value.consent)
            model.bind(BuiltInTunnelBinding("f".repeat(64), 2))
            assertEquals(device, model.state.value.subnet?.device)
            assertEquals("d".repeat(32), model.state.value.subnet?.connection?.id)
            assertTrue(model.state.value.cleanupRequired)
            assertNull(model.state.value.subnet?.review)
            assertNull(model.claimConsent(consent.id))
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            store.clear()
            try { assertTrue(queue.awaitTermination(5, TimeUnit.SECONDS)) }
            catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun accountChangeDuringEnteredCommandReleasesBusyButRetainsOriginalCleanup() {
        val queue = Executors.newSingleThreadExecutor()
        val model = DeviceMeshModel(RuntimeEnvironment.getApplication(), queue)
        val store = ViewModelStore().also { it.put("mesh", model) }
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val original = VpnOwner("a".repeat(64), 1, "original-provider")
        val subnetDevice = MeshDeviceUi("c".repeat(64), "Old device")
        val subnetReview = SubnetReviewUi("d".repeat(32), "subnet_connect", subnetDevice.id, "{}")
        val subnetExpectation = com.smallthingz.centeral.network.SubnetPacketExpectation(original.account,
            "e".repeat(64), subnetDevice.id, "original-instance", "10.22.0.0/24", 1, 1, 10000)
        val lateStartAdmitted = java.util.concurrent.atomic.AtomicBoolean(true)
        var primary: Throwable? = null
        try {
            model.bind(BuiltInTunnelBinding(original.account, 1))
            model.execute { epoch ->
                model.publish(epoch) { it.copy(subnet = SubnetUiState(subnetDevice, review = subnetReview)) }
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                lateStartAdmitted.set(model.admitSubnetStart(epoch, subnetReview, subnetExpectation))
                // The entered call acquired its owner before its stale reply was returned.
                model.retainUiOwner(MeshUiOwner(original, false))
                model.publish(epoch) { it.copy(review = MeshReviewUi("stale", listOf(MeshDeviceUi("c".repeat(64), "Old device")), emptyList()),
                    consent = MeshConsent("stale-consent", listOf("c".repeat(64)), epoch), phase = "starting") }
            }
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            assertTrue(model.state.value.busy)
            val replacement = BuiltInTunnelBinding("b".repeat(64), 2)
            model.bind(replacement)
            release.countDown()
            // Same executor barrier proves the original finally block actually completed.
            queue.submit { }.get(5, TimeUnit.SECONDS)
            val result = model.state.value
            assertEquals(replacement, result.binding)
            assertFalse(result.busy)
            assertEquals(original, result.owner)
            assertTrue(result.hasOriginalOwner)
            assertTrue(result.cleanupRequired)
            assertNull(result.review); assertNull(result.consent)
            assertNull(result.subnet?.review)
            assertFalse("Late confirmation cannot re-arm Start after account invalidation", lateStartAdmitted.get())
            assertFalse(org.robolectric.util.ReflectionHelpers.getField<Boolean>(model, "requestedStart"))
            assertNotEquals("starting", result.phase)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            release.countDown(); store.clear()
            try { assertTrue("Original executor is actually joined", queue.awaitTermination(5, TimeUnit.SECONDS)) }
            catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
        }
    }
}
