package com.smallthingz.centeralssh

import android.os.Looper
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import kotlinx.coroutines.Job
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.LockSupport

/** Busy-account lifecycle checks only; no native focus, provider, or network access. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
@LooperMode(LooperMode.Mode.PAUSED)
class ManagedShellFeatureBusyTest {
    private class Fixture(private val requests: ManagedShellRequests = noRequests) :
        ViewModelStoreOwner, AutoCloseable {
        override val viewModelStore = ViewModelStore()
        private val hosts = mutableListOf<ManagedShellFeature>()
        private val workers = mutableSetOf<ExecutorService>()

        fun attach(): ManagedShellFeature =
            ManagedShellFeature.attach(
                RuntimeEnvironment.getApplication(), this, requests,
            ).also { feature ->
                hosts += feature
                // This observes the real owner, rather than treating a callback as worker closure.
                workers += connectionWorker(feature.model.screen)
            }

        override fun close() {
            hosts.forEach { it.onDestroy() }
            viewModelStore.clear()
            for (worker in workers) {
                assertTrue("Owned connection worker must terminate",
                    worker.awaitTermination(5, TimeUnit.SECONDS))
            }
            shadowOf(Looper.getMainLooper()).idle()
        }
    }

    @Test fun initiallyBusyDefersBindingDiscoveryAndHostFocus() {
        Fixture().use { fixture ->
            val feature = fixture.attach()
            feature.updateAccount(account, 10, enabled = false)
            activate(feature)
            feature.model.ensureDiscovery()
            feature.model.refresh()
            shadowOf(Looper.getMainLooper()).idle()

            assertFalse(feature.model.providerEnabled)
            assertNull(feature.model.providerIdentity)
            assertNull(discoveryJob(feature.model))
            assertTrue(feature.visible)
            assertFalse(feature.resumed)
            assertFalse(feature.windowFocused)
            assertTrue(feature.model.screen.hosts.value.isEmpty())

            feature.updateAccount(account, 10, enabled = true)
            assertEquals(account to 10L, feature.model.providerIdentity)
            assertTrue(feature.model.providerEnabled)
            assertTrue(feature.resumed)
            assertTrue(feature.windowFocused)
        }
    }

    @Test fun transientBusyDefersProvisionalIdentityAndSameEpochPreservesState() {
        Fixture().use { fixture ->
            val feature = fixture.attach()
            feature.updateAccount(account, 20)
            val screen = feature.model.screen
            val retained = listOf(host("Retained shell"))
            screen.completeDiscovery(Result.success(retained))
            screen.error.value = "Retained feedback"
            activate(feature)

            feature.updateAccount(otherAccount, 21, enabled = false)
            feature.model.refresh()
            shadowOf(Looper.getMainLooper()).idle()
            assertEquals(account to 20L, feature.model.providerIdentity)
            assertSame(retained, screen.hosts.value)
            assertEquals("Retained feedback", screen.feedbackError)
            assertFalse(screen.loading.value)
            assertNull(discoveryJob(feature.model))

            feature.updateAccount(account, 20, enabled = true)
            assertSame(screen, feature.model.screen)
            assertEquals(account to 20L, feature.model.providerIdentity)
            assertSame(retained, screen.hosts.value)
            assertEquals("Retained feedback", screen.feedbackError)
            assertTrue(screen.canConnect)
        }
    }

    @Test fun completedNewEpochAfterBusyResetsOldDiscoveryOnlyWhenEnabled() {
        Fixture().use { fixture ->
            val feature = fixture.attach()
            feature.updateAccount(account, 30)
            val screen = feature.model.screen
            val retained = listOf(host("Old epoch"))
            screen.completeDiscovery(Result.success(retained))
            screen.error.value = "Old status"

            feature.updateAccount(account, 31, enabled = false)
            assertEquals(account to 30L, feature.model.providerIdentity)
            assertSame(retained, screen.hosts.value)

            feature.updateAccount(account, 31, enabled = true)
            assertEquals(account to 31L, feature.model.providerIdentity)
            assertTrue(screen.hosts.value.isEmpty())
            assertFalse(screen.canConnect)
            assertNull(screen.feedbackError)
            assertNull(screen.selected.value)
        }
    }

    @Test fun busyRevokesRetainedHostAndConfigurationKeyboardRestoration() {
        Fixture().use { fixture ->
            val old = fixture.attach()
            old.updateAccount(account, 40)
            activate(old)
            val input = Any()
            old.model.editorFocus.observe(old.host, input, true, true, true)
            old.onPause(changingConfigurations = true)
            old.onDestroy()

            val current = fixture.attach()
            assertSame(old.model, current.model)
            current.updateAccount(account, 40, enabled = false)
            activate(current)
            assertTrue(current.visible)
            assertFalse(current.resumed)
            assertFalse(current.windowFocused)
            assertFalse(current.model.editorFocus.takeRestoration(current.host, input, true, true))

            current.updateAccount(account, 40, enabled = true)
            assertTrue(current.resumed)
            assertTrue(current.windowFocused)
            assertFalse(current.model.editorFocus.takeRestoration(current.host, input, true, true))
            old.onWindowFocusChanged(false)
            assertTrue(current.windowFocused)
        }
    }

    @Test fun disabledDiscoveryCompletesWithoutReplacingRetainedResultsAndCanRefreshOnResume() {
        val provider = BlockingDiscovery()
        Fixture(provider).use { fixture ->
            val feature = fixture.attach()
            feature.updateAccount(account, 50)
            val screen = feature.model.screen
            val retained = listOf(host("Before account operation"))
            screen.completeDiscovery(Result.success(retained))
            screen.error.value = "Keep this feedback"
            feature.model.refresh()
            val oldJob = checkNotNull(discoveryJob(feature.model))
            var freshJob: Job? = null
            var primaryFailure: Throwable? = null
            try {
                shadowOf(Looper.getMainLooper()).idle()
                assertTrue("Discovery must reach the injected callback",
                    provider.entered.await(3, TimeUnit.SECONDS))

                feature.updateAccount(otherAccount, 51, enabled = false)
                assertFalse(feature.model.providerEnabled)
                assertEquals(account to 50L, feature.model.providerIdentity)
                assertTrue(oldJob.isCancelled)
                assertFalse(screen.loading.value)
                assertSame(retained, screen.hosts.value)
                feature.model.ensureDiscovery()
                feature.model.refresh()
                assertNull(discoveryJob(feature.model))

                provider.release.countDown()
                awaitMain("Canceled discovery must actually finish") { oldJob.isCompleted }
                assertSame(retained, screen.hosts.value)
                assertEquals("Keep this feedback", screen.feedbackError)
                assertFalse(screen.loading.value)
                val finishedOldCalls = provider.calls.size

                feature.updateAccount(account, 50, enabled = true)
                feature.model.ensureDiscovery()
                freshJob = checkNotNull(discoveryJob(feature.model))
                awaitMain("New discovery job must finish") { checkNotNull(freshJob).isCompleted }
                assertTrue(provider.calls.size > finishedOldCalls)
                assertTrue(screen.hosts.value.isEmpty())
                assertTrue(screen.canConnect)
                assertTrue(provider.calls.all { it.generation == 50L })
                assertTrue(provider.calls.filter { it.expectedAccount != null }
                    .all { it.expectedAccount == account })
                assertProviderScope(provider.calls.take(finishedOldCalls))
                assertProviderScope(provider.calls.drop(finishedOldCalls))
            } catch (failure: Throwable) {
                primaryFailure = failure
                throw failure
            } finally {
                provider.release.countDown()
                try {
                    feature.updateAccount(null, 52)
                    awaitMain("No captured discovery job may survive cleanup") {
                        oldJob.isCompleted && freshJob?.isCompleted != false
                    }
                } catch (cleanupFailure: Throwable) {
                    if (primaryFailure == null) throw cleanupFailure
                    primaryFailure.addSuppressed(cleanupFailure)
                }
            }
        }
    }

    @Test fun disabledActualOpenEntryRejectsAPreviouslyRetainedConnectCallback() {
        Fixture().use { fixture ->
            val feature = fixture.attach()
            feature.updateAccount(account, 60)
            val remote = host("Already displayed row")
            val screen = feature.model.screen
            screen.completeDiscovery(Result.success(listOf(remote)))
            feature.updateAccount(account, 60, enabled = false)

            // A retained callback is invoked directly, bypassing the current disabled UI predicate.
            // The worker's actual entry still must stop before consulting any provider.
            assertTrue(screen.connect(remote))
            awaitMain("Actual-entry rejection must settle") { !screen.loading.value }
            assertNull(screen.selected.value)
            assertNull(screen.panes.value.displayed)
            assertTrue(screen.feedbackError.orEmpty().contains("Wait for the account update"))
        }
    }

    private data class Call(
        val method: String,
        val operation: String,
        val expectedAccount: String?,
        val generation: Long,
        val providerGeneration: String?,
    )

    private class BlockingDiscovery : ManagedShellRequests {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val calls = CopyOnWriteArrayList<Call>()
        private val first = AtomicBoolean(true)

        override fun request(method: String, requestJson: String, expectedAccount: String?,
            accountGeneration: Long, expectedProviderGeneration: String?): String {
            val operation = JSONObject(requestJson).getString("operation")
            calls += Call(method, operation, expectedAccount, accountGeneration, expectedProviderGeneration)
            if (first.compareAndSet(true, false)) {
                entered.countDown()
                check(release.await(10, TimeUnit.SECONDS)) { "Test failed to release discovery" }
            }
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", account)
                "register_app" -> JSONObject()
                "list_devices" -> JSONArray().put(JSONObject().put("id", localDevice).put("current", true))
                "list_resources" -> JSONArray()
                else -> error("Unexpected discovery operation")
            }
            return JSONObject().put("result", "ok").put("data", data)
                .put("provider_generation", providerGeneration).toString()
        }
    }

    private fun activate(feature: ManagedShellFeature) {
        feature.show()
        feature.onResume()
        feature.onWindowFocusChanged(true)
    }

    private fun assertProviderScope(calls: List<Call>) {
        assertEquals("get_identity", calls.first().operation)
        assertEquals("request", calls.first().method)
        assertNull(calls.first().expectedAccount)
        assertNull(calls.first().providerGeneration)
        assertTrue(calls.drop(1).isNotEmpty())
        assertTrue(calls.drop(1).all {
            it.method == "request_for_owner" && it.expectedAccount == account &&
                it.providerGeneration == providerGeneration
        })
    }

    private fun discoveryJob(model: TerminalScreenModel): Job? =
        TerminalScreenModel::class.java.getDeclaredField("discovery").let { field ->
            field.isAccessible = true
            field.get(model) as? Job
        }

    private fun awaitMain(message: String, condition: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        do {
            shadowOf(Looper.getMainLooper()).idle()
            if (condition()) return
            LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(1))
        } while (System.nanoTime() < deadline)
        assertTrue(message, condition())
    }

    companion object {
        private val account = "a".repeat(64)
        private val otherAccount = "b".repeat(64)
        private val localDevice = "c".repeat(64)
        private val remoteDevice = "d".repeat(64)
        private val providerGeneration = "e".repeat(64)
        private val noRequests = ManagedShellRequests { _, _, _, _, _ ->
            error("Lifecycle-only test must not contact any provider")
        }
        private fun host(name: String) = HostRecord(
            "service", name, otherAccount, remoteDevice, "Test device", "tunnel", account,
        )

        private fun connectionWorker(screen: TerminalScreenState): ExecutorService {
            val connections = TerminalScreenState::class.java.getDeclaredField("connections").let {
                it.isAccessible = true
                it.get(screen)
            }
            return TerminalConnectionOwner::class.java.getDeclaredField("worker").let {
                it.isAccessible = true
                it.get(connections) as ExecutorService
            }
        }
    }
}
