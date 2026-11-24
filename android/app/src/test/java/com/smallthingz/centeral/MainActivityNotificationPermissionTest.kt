package com.smallthingz.centeral

import android.Manifest
import android.app.NotificationManager
import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.os.Looper
import androidx.core.content.ContextCompat
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.After
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.util.ReflectionHelpers
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], shadows = [MainActivityNotificationPermissionTest.NoNativeLibrary::class])
@LooperMode(LooperMode.Mode.PAUSED)
class MainActivityNotificationPermissionTest {
    @Before
    fun prepareTestApplication() {
        resetProcessAccountOwner()
        clearPendingProviderReadyForTest()
        NoNativeLibrary.bootstrapFailure = null
        NoNativeLibrary.bootstrapCalls.set(0)
        shadowOf(RuntimeEnvironment.getApplication()).denyPermissions(Manifest.permission.POST_NOTIFICATIONS)
    }

    @After
    fun releaseTestApplication() {
        resetProcessAccountOwner()
        clearPendingProviderReadyForTest()
    }

    @Test
    fun firstCreationRequestsNotificationsWhenPermissionIsDenied() {
        withActivity { owner ->
            assertNotificationsDenied(owner.get())
            assertNotificationRequest(owner.get())
        }
    }

    @Test
    fun savedRecreationDoesNotRepeatRequestWhilePermissionIsDenied() {
        val savedState = Bundle()
        withActivity { owner ->
            assertNotificationsDenied(owner.get())
            assertNotificationRequest(owner.get())
            owner.saveInstanceState(savedState)
        }

        withActivity(savedState) { owner ->
            assertNotificationsDenied(owner.get())
            assertNull(shadowOf(owner.get()).lastRequestedPermission)
        }
    }

    @Test
    fun freshLaunchRemainsEligibleAfterThePreviousActivityCloses() {
        withActivity { owner -> assertNotificationRequest(owner.get()) }
        withActivity { owner ->
            assertNotificationsDenied(owner.get())
            assertNotificationRequest(owner.get())
        }
    }

    @Test
    fun grantedPermissionDoesNotRequestAgainOnFirstCreation() {
        shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(Manifest.permission.POST_NOTIFICATIONS)

        withActivity { owner ->
            assertEquals(
                PackageManager.PERMISSION_GRANTED,
                ContextCompat.checkSelfPermission(owner.get(), Manifest.permission.POST_NOTIFICATIONS),
            )
            assertNull(shadowOf(owner.get()).lastRequestedPermission)
        }
    }

    @Test
    @Config(sdk = [28])
    fun preNotificationPermissionApiDoesNotRequestOnFirstCreation() {
        withActivity { owner ->
            assertNull(shadowOf(owner.get()).lastRequestedPermission)
        }
    }

    @Test
    fun retryOpeningAccountRestoresForegroundWithoutRecreatingTheActivity() {
        NoNativeLibrary.bootstrapFailure = IllegalStateException("fixture startup failure")
        withActivity {
            val account = processAccountOwner()
            assertTrue(account.reconcile())
            awaitIdle(account)
            assertEquals("fixture startup failure", account.snapshot().error)
            assertNull(shadowOf(RuntimeEnvironment.getApplication()).nextStartedService)

            val previous = Robolectric.buildService(CenteralBackgroundServiceTest.TestService::class.java).create()
            try {
                previous.get().onStartCommand(null, 0, 1)
                previous.get().postState(AccountOperationState(identity = Identity(false),
                    error = "fixture startup failure", bootstrapError = "fixture startup failure", revision = 2))
                shadowOf(Looper.getMainLooper()).idle()
                assertTrue(shadowOf(previous.get()).isForegroundStopped())
                assertNull(shadowOf(previous.get()).getLastForegroundNotification())
            } finally {
                previous.destroy()
            }

            NoNativeLibrary.bootstrapFailure = null
            assertTrue(account.reconcile()) // The production Retry opening account callback.
            awaitIdle(account)
            assertNull(account.snapshot().error)
            assertTrue(ReflectionHelpers.getField(requireNotNull(account.snapshot().identity), "authenticated"))
            assertEquals(2, NoNativeLibrary.bootstrapCalls.get())
            val ready = requireNotNull(shadowOf(RuntimeEnvironment.getApplication()).nextStartedService)
            assertEquals(
                ComponentName(RuntimeEnvironment.getApplication(), CenteralBackgroundService::class.java),
                ready.component,
            )

            val replacement = Robolectric.buildService(CenteralBackgroundServiceTest.TestService::class.java).create()
            try {
                replacement.get().onStartCommand(ready, 0, 1)
                assertFalse(shadowOf(replacement.get()).isForegroundStopped())
                assertNotNull(shadowOf(replacement.get()).getLastForegroundNotification())
                assertEquals(1, replacement.get().initializationCalls)
                assertEquals(listOf(false), replacement.get().observerRequests)
            } finally {
                replacement.destroy()
            }
        }
    }

    @Test
    @Config(application = RecoverableForegroundApplication::class)
    fun visibleRetryCanRecoverWhileBootstrapStillOwnsTheAccountWorker() {
        val application = RuntimeEnvironment.getApplication() as RecoverableForegroundApplication
        application.blockFirstReady = true
        withActivity { owner ->
            val account = processAccountOwner()
            try {
                assertTrue(account.reconcile())
                assertTrue(application.readyEntered.await(3, TimeUnit.SECONDS))
                assertEquals(AccountOperation.Bootstrap, account.snapshot().operation)
                assertFalse(account.reconcile())

                // Drive MainActivity.onStart while account reconciliation still cannot run.
                application.rejectReady = false
                owner.start()
                val ready = requireNotNull(shadowOf(application).nextStartedService)
                acknowledgeReady(ready)
                application.releaseReady.countDown()
                awaitIdle(account)
                assertTrue(ReflectionHelpers.getField(requireNotNull(account.snapshot().identity), "authenticated"))
                assertNull(account.snapshot().error)
                assertEquals(1, NoNativeLibrary.bootstrapCalls.get())
                assertFalse(CenteralBackgroundService.retryPendingProviderReady(application))
                assertNull(shadowOf(application).nextStartedService)
            } finally {
                application.releaseReady.countDown()
            }
        }
    }

    @Test
    @Config(application = RecoverableForegroundApplication::class)
    fun visibleRetryCanRecoverWhileDashboardWorkBlocksReconciliation() {
        val application = RuntimeEnvironment.getApplication() as RecoverableForegroundApplication
        withActivity {
            val account = processAccountOwner()
            assertTrue(account.reconcile())
            awaitIdle(account)
            val identity = requireNotNull(account.snapshot().identity)
            assertNull(account.snapshot().error)
            assertNull(shadowOf(application).nextStartedService)
            val ui = Any()
            account.attachDashboardUi(ui, identity, account.snapshot().accountGeneration)
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            try {
                assertTrue(account.submitDashboard(identity, ui, DashboardRequest.Mutation) {
                    entered.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    null
                })
                assertTrue(entered.await(3, TimeUnit.SECONDS))
                assertFalse(account.reconcile())
                application.rejectReady = false
                assertTrue(CenteralBackgroundService.retryPendingProviderReady(application))
                acknowledgeReady(requireNotNull(shadowOf(application).nextStartedService))
                assertEquals(DashboardRequest.Mutation, account.snapshot().dashboard.operation)
                assertEquals(identity, account.snapshot().identity)
                assertNull(account.snapshot().error)
                assertFalse(CenteralBackgroundService.retryPendingProviderReady(application))
            } finally {
                release.countDown()
                account.detachDashboardUi(ui)
            }
        }
    }

    private fun acknowledgeReady(intent: Intent) {
        val service = Robolectric.buildService(CenteralBackgroundServiceTest.TestService::class.java).create()
        try {
            service.get().onStartCommand(intent, 0, 1)
            assertNotNull(shadowOf(service.get()).getLastForegroundNotification())
            assertEquals(listOf(false), service.get().observerRequests)
        } finally {
            service.destroy()
        }
    }

    class RecoverableForegroundApplication : CenteralApplication() {
        @Volatile var rejectReady = true
        @Volatile var blockFirstReady = false
        val readyEntered = CountDownLatch(1)
        val releaseReady = CountDownLatch(1)
        private val readyCalls = AtomicInteger()

        override fun startForegroundService(service: Intent): ComponentName? {
            if (service.action == "com.smallthingz.centeral.PROVIDER_READY") {
                val first = readyCalls.incrementAndGet() == 1
                if (first && blockFirstReady) {
                    readyEntered.countDown()
                    check(releaseReady.await(3, TimeUnit.SECONDS))
                    throw IllegalStateException("fixture delayed background start denial")
                }
                if (rejectReady) throw IllegalStateException("fixture background start denied")
            }
            return super.startForegroundService(service)
        }
    }

    @Suppress("UNCHECKED_CAST")
    private fun processAccountOwner(): AccountOperationOwner<Any> =
        requireNotNull(ReflectionHelpers.getStaticField<Any?>(
            Class.forName("com.smallthingz.centeral.ProcessAccountOperations"),
            "owner",
        )) as AccountOperationOwner<Any>

    private fun awaitIdle(owner: AccountOperationOwner<*>) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (owner.snapshot().operation != null && System.nanoTime() < deadline) Thread.sleep(5)
        assertNull("Account worker must finish", owner.snapshot().operation)
    }

    private fun resetProcessAccountOwner() {
        // Robolectric changes Application/filesDir between methods while reusing this singleton.
        // Preserve it across the multiple activities within each test, as in one real process.
        val processOwner = Class.forName("com.smallthingz.centeral.ProcessAccountOperations")
        val previous = ReflectionHelpers.getStaticField<AccountOperationOwner<*>?>(processOwner, "owner")
        previous?.let {
            it.close()
            val worker = ReflectionHelpers.getField<ExecutorService>(it, "worker")
            assertTrue("Account worker must be joined", worker.awaitTermination(3, TimeUnit.SECONDS))
        }
        ReflectionHelpers.setStaticField(processOwner, "owner", null)
        ReflectionHelpers.setStaticField(processOwner, "filesPath", null)
    }

    private fun assertNotificationsDenied(activity: MainActivity) {
        assertEquals(
            PackageManager.PERMISSION_DENIED,
            ContextCompat.checkSelfPermission(activity, Manifest.permission.POST_NOTIFICATIONS),
        )
    }

    private fun assertNotificationRequest(activity: MainActivity) {
        val request = requireNotNull(shadowOf(activity).lastRequestedPermission)
        assertEquals(1001, request.requestCode)
        assertArrayEquals(arrayOf(Manifest.permission.POST_NOTIFICATIONS), request.requestedPermissions)
    }

    private fun withActivity(
        savedState: Bundle? = null,
        block: (ActivityController<MainActivity>) -> Unit,
    ) {
        Robolectric.buildActivity(MainActivity::class.java).use { owner ->
            owner.create(savedState)
            val activity = owner.get()
            // The real initializer and service-start request must still run successfully.
            assertNotNull(
                activity.getSystemService(NotificationManager::class.java)
                    .getNotificationChannel("centeral_apps"),
            )
            val application = shadowOf(RuntimeEnvironment.getApplication())
            val service = requireNotNull(application.nextStartedService)
            assertEquals(ComponentName(activity, CenteralBackgroundService::class.java), service.component)
            assertNull(application.nextStartedService)
            block(owner)
        }
    }

    // Only omit the host-incompatible JNI load. MainActivity.onCreate, RustBridge.initialize,
    // ContextCompat checks and Activity.requestPermissions all retain their real implementations.
    @Implements(value = RustBridge::class, isInAndroidSdk = false)
    class NoNativeLibrary {
        @Implementation
        fun nativeBootstrap(filesDir: String): String {
            bootstrapCalls.incrementAndGet()
            bootstrapFailure?.let { throw it }
            return """{"authenticated":true,"public_id":"fixture-account"}"""
        }

        companion object {
            @Volatile
            var bootstrapFailure: RuntimeException? = null
            val bootstrapCalls = AtomicInteger()

            @JvmStatic
            @Implementation
            fun __staticInitializer__() {
                ReflectionHelpers.setStaticField(
                    RustBridge::class.java,
                    "INSTANCE",
                    Shadow.newInstanceOf(RustBridge::class.java),
                )
            }
        }
    }
}
