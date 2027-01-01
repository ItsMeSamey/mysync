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
import org.junit.Rule
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.rules.TestRule
import org.junit.runners.model.Statement
import java.util.concurrent.atomic.AtomicReference
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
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
    private class NotificationFixture(val app: CenteralApplication) : AutoCloseable {
        private val process = ProcessAccountOperations::class.java
        private val path = app.filesDir.absolutePath
        private val ready = ReflectionHelpers.getStaticField<AtomicReference<String?>>(CenteralBackgroundService::class.java, "pendingProviderReady")
        private val owners = MainRootFixtureOwners(app)
        private var account: AccountOperationOwner<Identity>? = null
        private var recovery: ManagedRemovalRecoveryModel? = null
        private var admitted = false
        var controllerOpen = false
        private val observedReady = mutableSetOf<String>()
        private val readyIntents = java.util.ArrayDeque<Intent>()
        private val normalIntents = java.util.ArrayDeque<Intent>()
        private val serviceStarts = ReflectionHelpers.getStaticField<AtomicReference<Any?>>(CenteralBackgroundService::class.java, "serviceStartOwnership")
        fun expectedOrdinaryStart() = if (serviceStarts.get() == null) 1 else 0
        fun nextOrdinary(): Intent? = normalIntents.pollFirst()
        fun discardUndeliveredOrdinaryStart() {
            // The Robolectric fixture may observe but deliberately not deliver
            // an ordinary start. No actual Service owner may be cleared here.
            val prior = serviceStarts.get()
            if (prior != null) {
                check(prior.javaClass.simpleName == "OrdinaryStartRequest")
                check(serviceStarts.compareAndSet(prior, null))
            }
            normalIntents.clear()
        }

        // The actual manifest ContentProvider starts the service before the Activity.
        // Distinguish that ordinary intent from Activity startup and concrete READY delivery.
        fun captureServiceStarts(allowReady: Boolean): Int {
            var normal = 0
            val application = shadowOf(app)
            while (true) {
                val intent = application.nextStartedService ?: break
                check(intent.component == ComponentName(app, CenteralBackgroundService::class.java)) {
                    "Unowned service start in notification fixture"
                }
                if (intent.action == null) {
                    check(intent.extras == null) { "Unexpected ordinary provider-start extras" }
                    normal++
                    normalIntents.add(intent)
                } else {
                    check(allowReady && intent.action == "com.smallthingz.centeral.PROVIDER_READY")
                    val generation = checkNotNull(intent.getStringExtra("provider_process_generation"))
                    val request = checkNotNull(intent.getStringExtra("provider_ready_request"))
                    check(generation == ReflectionHelpers.getStaticField<String>(CenteralBackgroundService::class.java, "processGeneration"))
                    check(java.util.UUID.fromString(request).toString() == request)
                    observedReady.add(request)
                    readyIntents.add(intent)
                }
            }
            return normal
        }

        fun nextReady(): Intent? {
            check(captureServiceStarts(allowReady = true) == 0)
            return readyIntents.pollFirst()
        }

        fun requireEmptyAccount() = synchronized(ProcessAccountOperations) {
            check(ReflectionHelpers.getStaticField<Any?>(process, "owner") == null &&
                ReflectionHelpers.getStaticField<String?>(process, "filesPath") == null) { "Previous account fixture still owns the process" }
            check(ready.get() == null) { "Previous fixture still owns provider-ready" }
        }

        fun acquire() {
            if (admitted) {
                current()
                return
            }
            synchronized(ProcessAccountOperations) {
                requireEmptyAccount()
                account = ProcessAccountOperations.get(app)
            }
            owners.acquire()
            synchronized(ManagedRemovalRecoveryModel.Companion) {
                val type = ManagedRemovalRecoveryModel::class.java
                check(ReflectionHelpers.getStaticField<Any?>(type, "instance") == null &&
                    ReflectionHelpers.getStaticField<Any?>(type, "application") == null) { "Previous removal recovery fixture remains" }
                recovery = ManagedRemovalRecoveryModel.get(app)
            }
            admitted = true
        }

        fun current(): AccountOperationOwner<Identity> = synchronized(ProcessAccountOperations) {
            checkNotNull(account).also {
                check(ReflectionHelpers.getStaticField<Any?>(process, "owner") === it &&
                    ReflectionHelpers.getStaticField<String?>(process, "filesPath") == path) { "Fixture account replaced" }
            }
        }

        override fun close() {
            if (account == null) return // In particular, a rejected contender owns nothing.
            val owned = current()
            check(!controllerOpen) { "Fixture Activity has not closed" }
            owners.close()
            recovery?.let { model ->
                val type = ManagedRemovalRecoveryModel::class.java
                fun checkRecovery() = check(ReflectionHelpers.getStaticField<Any?>(type, "instance") === model &&
                    ReflectionHelpers.getStaticField<Any?>(type, "application") === app && model.state.value.active == null)
                synchronized(ManagedRemovalRecoveryModel.Companion) { checkRecovery() }
                val scope = ReflectionHelpers.getField<CoroutineScope>(model, "scope")
                runBlocking { withTimeout(3_000) { scope.coroutineContext.job.cancelAndJoin() } }
                synchronized(ManagedRemovalRecoveryModel.Companion) {
                    checkRecovery()
                    ReflectionHelpers.setStaticField(type, "instance", null)
                    ReflectionHelpers.setStaticField(type, "application", null)
                    recovery = null
                }
            }
            current()
            owned.close()
            val worker = ReflectionHelpers.getField<ExecutorService>(owned, "worker")
            val preparation = ReflectionHelpers.getField<ExecutorService>(owned, "preparationWorker")
            val joined = worker.awaitTermination(3, TimeUnit.SECONDS)
            check(preparation.awaitTermination(3, TimeUnit.SECONDS) && joined) { "Both fixture account workers must join" }
            drainMainRootFixtureCallbacks()
            // Both original workers have now joined; observe any exact late READY
            // generated by this fixture before clearing only its own pending slot.
            check(captureServiceStarts(allowReady = true) == 0)
            discardUndeliveredOrdinaryStart()
            synchronized(ProcessAccountOperations) {
                current()
                val pending = ready.get()
                if (pending != null) {
                    check(pending in observedReady || pending == (app as? RecoverableForegroundApplication)?.attemptedReady) {
                        "Unknown provider-ready request; not clearing the process slot"
                    }
                }
                check(ready.compareAndSet(pending, null))
                ReflectionHelpers.setStaticField(process, "owner", null)
                ReflectionHelpers.setStaticField(process, "filesPath", null)
                account = null
                admitted = false
            }
        }
    }

    private lateinit var fixture: NotificationFixture

    @get:Rule
    val processLifetime = TestRule { base, _ ->
        object : Statement() {
            override fun evaluate() {
                NotificationFixture(RuntimeEnvironment.getApplication() as CenteralApplication).use {
                    fixture = it
                    base.evaluate()
                }
            }
        }
    }

    @Before
    fun prepareTestApplication() {
        fixture.requireEmptyAccount()
        // A merged-manifest Provider can already have issued its one ordinary
        // start. Consume only that known startup, not another account's READY.
        check(fixture.captureServiceStarts(allowReady = false) in 0..1)
        fixture.discardUndeliveredOrdinaryStart()
        NoNativeLibrary.bootstrapFailure = null
        NoNativeLibrary.bootstrapCalls.set(0)
        shadowOf(RuntimeEnvironment.getApplication()).denyPermissions(Manifest.permission.POST_NOTIFICATIONS)
    }

    @Test
    fun rejectedNotificationFixtureLeavesTheOriginalAccountRunning() {
        fixture.acquire()
        val original = fixture.current()
        val rejected = assertThrows(IllegalStateException::class.java) {
            NotificationFixture(fixture.app).use { it.acquire() }
        }
        assertTrue(rejected.message.orEmpty().contains("Previous account fixture"))
        assertSame(original, fixture.current())
        for (field in listOf("worker", "preparationWorker")) {
            assertFalse(ReflectionHelpers.getField<ExecutorService>(original, field).isShutdown)
        }
    }

    @Test
    fun failedOrdinaryServiceRetriesOnRealActivityStartAndPermissionReturnOnlyOnce() {
        // Bootstrap failure produces no provider-ready token; this is the
        // original missing ordinary lifecycle retry path, not a ready replay.
        NoNativeLibrary.bootstrapFailure = IllegalStateException("owned startup unavailable")
        withActivity { controller ->
            val account = fixture.current()
            awaitIdle(account)
            val original = requireNotNull(fixture.nextOrdinary())
            val failed = Robolectric.buildService(CenteralBackgroundServiceTest.TestService::class.java).create()
            try {
                shadowOf(failed.get()).setThrowInStartForeground(IllegalStateException("owned promotion denied"))
                assertEquals(android.app.Service.START_NOT_STICKY, failed.get().onStartCommand(original, 0, 1))
                assertEquals(0, failed.get().initializationCalls)
            } finally { failed.destroy() }
            controller.start()
            awaitIdle(account)
            assertEquals(1, fixture.captureServiceStarts(allowReady = true))
            val retry = requireNotNull(fixture.nextOrdinary())
            val replacement = Robolectric.buildService(CenteralBackgroundServiceTest.TestService::class.java).create()
            try {
                replacement.get().onStartCommand(retry, 0, 1)
                assertEquals(1, replacement.get().initializationCalls)
                shadowOf(fixture.app).grantPermissions(Manifest.permission.POST_NOTIFICATIONS)
                controller.get().onRequestPermissionsResult(1001, arrayOf(Manifest.permission.POST_NOTIFICATIONS), intArrayOf(PackageManager.PERMISSION_GRANTED))
                assertEquals(0, fixture.captureServiceStarts(allowReady = true))
                replacement.get().emitState(AccountOperationState(identity = Identity(false), bootstrapError = "owned later startup failed"))
                assertTrue(shadowOf(replacement.get()).isForegroundStopped())
                controller.get().onRequestPermissionsResult(1001, arrayOf(Manifest.permission.POST_NOTIFICATIONS), intArrayOf(PackageManager.PERMISSION_GRANTED))
                assertEquals(1, fixture.captureServiceStarts(allowReady = true))
                val permissionRetry = requireNotNull(fixture.nextOrdinary())
                controller.get().onRequestPermissionsResult(1001, arrayOf(Manifest.permission.POST_NOTIFICATIONS), intArrayOf(PackageManager.PERMISSION_GRANTED))
                assertEquals(0, fixture.captureServiceStarts(allowReady = true))
                replacement.get().onStartCommand(permissionRetry, 0, 2)
                assertEquals(2, replacement.get().initializationCalls)
                assertNotNull(shadowOf(replacement.get()).getLastForegroundNotification())
            } finally { replacement.destroy() }
        }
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
    fun completedConstructionBootstrapIsNotRepeatedAtFirstStartButLaterResumeReconciles() {
        withActivity { owner ->
            val account = fixture.current()
            awaitIdle(account)
            assertNull(account.snapshot().bootstrapError)
            assertTrue(requireNotNull(account.snapshot().identity).authenticated)
            assertEquals(1, NoNativeLibrary.bootstrapCalls.get())
            val originalGeneration = account.snapshot().accountGeneration
            owner.start()
            awaitIdle(account)
            assertEquals(1, NoNativeLibrary.bootstrapCalls.get())
            assertEquals(originalGeneration, account.snapshot().accountGeneration)
            // Robolectric restart invokes Android performRestart(true), which
            // already calls performStart; calling start again would fabricate
            // a second lifecycle transition.
            owner.stop().restart()
            awaitIdle(account)
            assertEquals(2, NoNativeLibrary.bootstrapCalls.get())
            assertEquals(originalGeneration, account.snapshot().accountGeneration)
        }
    }

    @Test
    fun failedConstructionBootstrapCanRetryAtFirstStart() {
        NoNativeLibrary.bootstrapFailure = IllegalStateException("construction startup failed")
        withActivity { owner ->
            val account = fixture.current()
            awaitIdle(account)
            assertEquals("construction startup failed", account.snapshot().bootstrapError)
            assertEquals(1, NoNativeLibrary.bootstrapCalls.get())
            NoNativeLibrary.bootstrapFailure = null
            owner.start()
            awaitIdle(account)
            assertNull(account.snapshot().bootstrapError)
            assertTrue(requireNotNull(account.snapshot().identity).authenticated)
            assertEquals(2, NoNativeLibrary.bootstrapCalls.get())
        }
    }

    @Test
    fun retryOpeningAccountRestoresForegroundWithoutRecreatingTheActivity() {
        NoNativeLibrary.bootstrapFailure = IllegalStateException("fixture startup failure")
        withActivity {
            val account = fixture.current()
            // MainActivity subscribes and starts initial account bootstrap itself.
            awaitIdle(account)
            assertEquals("fixture startup failure", account.snapshot().error)
            assertNull(fixture.nextReady())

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
            assertTrue(requireNotNull(account.snapshot().identity).authenticated)
            assertEquals(2, NoNativeLibrary.bootstrapCalls.get())
            val ready = requireNotNull(fixture.nextReady())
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
            val account = fixture.current()
            try {
                // Activity subscription already owns initial bootstrap.
                assertTrue(application.readyEntered.await(3, TimeUnit.SECONDS))
                assertEquals(AccountOperation.Bootstrap, account.snapshot().operation)
                assertFalse(account.reconcile())

                // Drive MainActivity.onStart while account reconciliation still cannot run.
                application.rejectReady = false
                owner.start()
                val ready = requireNotNull(fixture.nextReady())
                acknowledgeReady(ready)
                application.releaseReady.countDown()
                awaitIdle(account)
                assertTrue(requireNotNull(account.snapshot().identity).authenticated)
                assertNull(account.snapshot().error)
                assertEquals(1, NoNativeLibrary.bootstrapCalls.get())
                assertFalse(CenteralBackgroundService.retryPendingProviderReady(application))
                assertNull(fixture.nextReady())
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
            val account = fixture.current()
            // The mounted Activity already requested bootstrap.
            awaitIdle(account)
            val identity = requireNotNull(account.snapshot().identity)
            assertNull(account.snapshot().error)
            assertNull(fixture.nextReady())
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
                acknowledgeReady(requireNotNull(fixture.nextReady()))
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
        @Volatile var attemptedReady: String? = null
        @Volatile var rejectReady = true
        @Volatile var blockFirstReady = false
        val readyEntered = CountDownLatch(1)
        val releaseReady = CountDownLatch(1)
        private val readyCalls = AtomicInteger()

        override fun startForegroundService(service: Intent): ComponentName? {
            if (service.action == "com.smallthingz.centeral.PROVIDER_READY") {
                attemptedReady = service.getStringExtra("provider_ready_request")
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

    private fun awaitIdle(owner: AccountOperationOwner<*>) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (owner.snapshot().operation != null && System.nanoTime() < deadline) Thread.sleep(5)
        assertNull("Account worker must finish", owner.snapshot().operation)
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
        fixture.acquire()
        check(!fixture.controllerOpen)
        val owner = Robolectric.buildActivity(MainActivity::class.java)
        fixture.controllerOpen = true
        AutoCloseable { try { owner.close() } finally { fixture.controllerOpen = false } }.use {
            val ordinaryExpected = fixture.expectedOrdinaryStart()
            owner.create(savedState)
            val activity = owner.get()
            // The real initializer and service-start request must still run successfully.
            assertNotNull(
                activity.getSystemService(NotificationManager::class.java)
                    .getNotificationChannel("centeral_apps"),
            )
            // Ready may race the ordinary Activity start; retain the exact
            // intent for its recovery assertion rather than miscounting it.
            assertEquals(ordinaryExpected, fixture.captureServiceStarts(allowReady = true))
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
