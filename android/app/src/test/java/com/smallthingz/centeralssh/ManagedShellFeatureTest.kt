package com.smallthingz.centeralssh

import android.app.Application
import android.os.Looper
import androidx.lifecycle.ViewModelProvider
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
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.LockSupport

/** Host/JVM lifecycle evidence only: these tests do not claim native input or shell execution. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
@LooperMode(LooperMode.Mode.PAUSED)
class ManagedShellFeatureTest {
    private class Owner : ViewModelStoreOwner, AutoCloseable {
        override val viewModelStore = ViewModelStore()
        override fun close() = viewModelStore.clear()
    }

    private val application: Application get() = RuntimeEnvironment.getApplication()

    private fun attach(owner: Owner, requests: ManagedShellRequests = noRequests) =
        ManagedShellFeature.attach(application, owner, requests)

    private fun activate(feature: ManagedShellFeature) {
        feature.show()
        feature.onResume()
        feature.onWindowFocusChanged(true)
    }

    @Test fun defaultAndroidFactoryStillConstructsStandaloneModel() {
        Owner().use { owner ->
            val model = ViewModelProvider(owner,
                ViewModelProvider.AndroidViewModelFactory.getInstance(application))
                .get(TerminalScreenModel::class.java)
            assertSame(application, model.getApplication<Application>())
        }
    }

    @Test fun tabChangeRetainsModelAndDiscoveryButNeverReopensTheKeyboard() {
        Owner().use { owner ->
            val feature = attach(owner)
            feature.updateAccount(account, 11)
            val screen = feature.model.screen
            val remote = host("retained")
            screen.completeDiscovery(Result.success(listOf(remote)))
            activate(feature)
            val input = Any()
            feature.model.editorFocus.observe(feature.host, input, true, true, true)

            feature.hide()
            assertFalse(feature.visible)
            assertFalse(feature.resumed)
            assertFalse(feature.windowFocused)
            assertEquals(listOf(remote), screen.hosts.value)

            feature.show()
            assertTrue(feature.resumed)
            assertTrue(feature.windowFocused)
            assertSame(screen, feature.model.screen)
            assertFalse(feature.model.editorFocus.takeRestoration(feature.host, input, true, true))
            assertEquals(listOf(remote), screen.hosts.value)
        }
    }

    @Test fun configurationRecreationRetainsEditingHandoffAndRejectsOldHostCallbacks() {
        Owner().use { owner ->
            val old = attach(owner)
            old.updateAccount(account, 12)
            activate(old)
            val retained = old.model
            val input = Any()
            retained.editorFocus.observe(old.host, input, true, true, true)

            old.onPause(changingConfigurations = true)
            old.hide()
            old.onDestroy()
            val current = attach(owner)
            current.updateAccount(account, 12)
            activate(current)

            assertSame(retained, current.model)
            old.onWindowFocusChanged(false)
            old.onPause(changingConfigurations = false)
            old.hide()
            assertTrue(retained.editorFocus.takeRestoration(current.host, input, true, true))
            assertFalse(retained.editorFocus.takeRestoration(current.host, input, true, true))
        }
    }

    @Test fun ordinaryPauseAndHiddenKeyboardDoNotBecomeConfigurationRestoration() {
        for ((changingConfigurations, keyboardVisible) in listOf(false to true, true to false)) {
            Owner().use { owner ->
                val old = attach(owner)
                old.updateAccount(account, 13)
                activate(old)
                val input = Any()
                old.model.editorFocus.observe(old.host, input, true, keyboardVisible, true)
                old.onPause(changingConfigurations)
                old.onDestroy()

                val current = attach(owner)
                current.updateAccount(account, 13)
                activate(current)
                assertFalse(current.model.editorFocus.takeRestoration(current.host, input, true, true))
            }
        }
    }

    @Test fun sameAccountNewGenerationInvalidatesDiscoveryEvenWhileRouteIsHidden() {
        Owner().use { owner ->
            val feature = attach(owner)
            feature.updateAccount(account, 20)
            val screen = feature.model.screen
            screen.completeDiscovery(Result.success(listOf(host("old"))))
            assertTrue(screen.canConnect)

            feature.hide()
            feature.updateAccount(account, 21)
            assertTrue(screen.hosts.value.isEmpty())
            assertFalse(screen.canConnect)
            assertNull(screen.selected.value)
            assertEquals(account to 21L, feature.model.providerIdentity)

            screen.completeDiscovery(Result.success(listOf(host("new"))))
            feature.updateAccount(null, 22)
            assertNull(feature.model.providerIdentity)
            assertTrue(screen.hosts.value.isEmpty())
            assertFalse(screen.canConnect)
        }
    }

    @Test fun oldDiscoveryKeepsItsCapturedGenerationAndCannotReplaceNewResults() {
        val provider = RecordingProvider(blockFirstGeneration = 30)
        Owner().use { owner ->
            val feature = attach(owner, provider)
            feature.updateAccount(account, 30)
            feature.model.refresh()
            val oldJob = discoveryJob(feature.model)
            var newJob: Job? = null
            var primaryFailure: Throwable? = null
            try {
                shadowOf(Looper.getMainLooper()).idle()
                assertTrue("Old identity request must reach the injected transport",
                    provider.entered.await(3, TimeUnit.SECONDS))

                feature.updateAccount(account, 31)
                feature.model.refresh()
                newJob = discoveryJob(feature.model)
                awaitMain("New discovery result") {
                    !feature.model.screen.loading.value &&
                        feature.model.screen.hosts.value.singleOrNull()?.name == "Shell 31"
                }
                provider.release.countDown()
                awaitMain("Both captured discovery jobs must complete") {
                    oldJob.isCompleted && checkNotNull(newJob).isCompleted
                }

                assertEquals("Shell 31", feature.model.screen.hosts.value.single().name)
                assertEquals(providerTokenFor(31), feature.model.screen.hosts.value.single().providerGeneration)
                assertEquals(account to 31L, feature.model.providerIdentity)
                val oldCalls = provider.calls.filter { it.generation == 30L }
                val newCalls = provider.calls.filter { it.generation == 31L }
                assertEquals(expectedDiscoveryOperations, oldCalls.map { it.operation })
                assertEquals(expectedDiscoveryOperations, newCalls.map { it.operation })
                assertTrue(provider.calls.all { it.generation == 30L || it.generation == 31L })
                assertScoped(oldCalls, providerTokenFor(30))
                assertScoped(newCalls, providerTokenFor(31))
            } catch (failure: Throwable) {
                primaryFailure = failure
                throw failure
            } finally {
                provider.release.countDown()
                try {
                    feature.updateAccount(null, 32)
                    awaitMain("No discovery job may survive test cleanup") {
                        oldJob.isCompleted && (newJob?.isCompleted != false)
                    }
                } catch (cleanupFailure: Throwable) {
                    if (primaryFailure == null) throw cleanupFailure
                    primaryFailure.addSuppressed(cleanupFailure)
                }
            }
        }
    }

    @Test fun displayedAccountMismatchStopsBeforeRegistrationOrDiscoveryMutation() {
        val calls = mutableListOf<String>()
        val client = CenteralClient { _, json, _, _ ->
            val operation = JSONObject(json).getString("operation")
            calls += operation
            check(operation == "get_identity") { "No mutating request is allowed after account mismatch" }
            response(JSONObject().put("public_key", otherAccount))
        }
        val failure = assertThrows(IllegalStateException::class.java) { client.discover(account) }
        assertTrue(failure.message.orEmpty().contains("account changed"))
        assertEquals(listOf("get_identity"), calls)
    }

    private data class Call(
        val method: String,
        val operation: String,
        val account: String?,
        val generation: Long,
        val providerGeneration: String?,
    )

    private class RecordingProvider(private val blockFirstGeneration: Long) : ManagedShellRequests {
        val calls = CopyOnWriteArrayList<Call>()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        private val first = AtomicBoolean(true)

        override fun request(
            method: String,
            requestJson: String,
            expectedAccount: String?,
            accountGeneration: Long,
            expectedProviderGeneration: String?,
        ): String {
            val operation = JSONObject(requestJson).getString("operation")
            calls += Call(method, operation, expectedAccount, accountGeneration, expectedProviderGeneration)
            if (accountGeneration == blockFirstGeneration && first.compareAndSet(true, false)) {
                entered.countDown()
                check(release.await(10, TimeUnit.SECONDS)) { "Test did not release the old discovery" }
            }
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", account)
                "register_app" -> JSONObject()
                "list_devices" -> JSONArray().put(JSONObject().put("id", localDevice).put("current", true))
                "list_resources" -> JSONArray().put(JSONObject().put("kind", "key_value")
                    .put("key", JSONObject().put("app_id", CenteralClient.APP_ID)
                        .put("resource_id", "resource-" + accountGeneration)))
                "kv_get" -> {
                    val record = JSONObject().put("active", true)
                        .put("service_id", "service-" + accountGeneration)
                        .put("name", "Shell " + accountGeneration)
                        .put("account_id", otherAccount).put("device_id", remoteDevice)
                        .put("device_name", "Test device").put("tunnel_id", "tunnel-" + accountGeneration)
                    JSONArray().apply {
                        record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) }
                    }
                }
                else -> error("Unexpected test operation: " + operation)
            }
            return response(data, providerTokenFor(accountGeneration))
        }
    }

    // Observe the actual launched job; a callback-return marker is too early for coroutine closure.
    private fun discoveryJob(model: TerminalScreenModel): Job =
        TerminalScreenModel::class.java.getDeclaredField("discovery").let { field ->
            field.isAccessible = true
            checkNotNull(field.get(model) as? Job)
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

    private fun assertScoped(calls: List<Call>, providerGeneration: String) {
        assertEquals("request", calls.first().method)
        assertNull(calls.first().account)
        assertNull(calls.first().providerGeneration)
        assertTrue(calls.drop(1).all {
            it.method == "request_for_owner" && it.account == account &&
                it.providerGeneration == providerGeneration
        })
    }

    companion object {
        private val account = "a".repeat(64)
        private val otherAccount = "b".repeat(64)
        private val localDevice = "c".repeat(64)
        private val remoteDevice = "d".repeat(64)
        private val noRequests = ManagedShellRequests { _, _, _, _, _ ->
            error("Lifecycle-only test must not contact a provider")
        }
        private val expectedDiscoveryOperations =
            listOf("get_identity", "register_app", "list_devices", "list_resources", "kv_get")

        private fun providerTokenFor(accountGeneration: Long) = accountGeneration.toString(16).padStart(64, '0')
        private fun response(data: Any, providerGeneration: String = providerTokenFor(0)) =
            JSONObject().put("result", "ok").put("data", data)
                .put("provider_generation", providerGeneration).toString()
        private fun host(name: String) = HostRecord("service", name, otherAccount,
            remoteDevice, "Test device", "tunnel", account)
    }
}
