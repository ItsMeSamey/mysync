package com.smallthingz.centeral

import android.app.NotificationManager
import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicReference
import org.junit.After
import org.junit.Before
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ServiceController
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
@LooperMode(LooperMode.Mode.PAUSED)
class CenteralBackgroundServiceTest {
    private val controllers = mutableListOf<ServiceController<TestService>>()
    @Before fun setUp() = clearPendingProviderReadyForTest()
    @After fun tearDown() {
        controllers.asReversed().forEach { it.destroy() }
        controllers.clear()
        idle()
        clearPendingProviderReadyForTest()
    }

    @Test fun throwingOwnerCloseStillRetiresEveryOriginalAndAllowsForegroundRetry() {
        val app = RuntimeEnvironment.getApplication()
        val controller = createService()
        val service = controller.get()
        service.onStartCommand(null, 0, 1)
        val failure = IllegalStateException("owned close failed")
        val later = IllegalStateException("owned later close failed")
        service.rejectLocalClose["Keyboard"] = failure
        service.rejectLocalClose["Passwords"] = later
        try {
            assertSame(failure, assertThrows(IllegalStateException::class.java) { service.onDestroy() })
            assertArrayEquals(arrayOf<Throwable>(later), failure.suppressed)
            assertEquals(listOf("Keyboard", "ResourceWake", "MyFmDemand", "typed-keyboard", "typed-mail",
                "typed-control", "typed-fm", "Passwords", "MyFmUpload"), service.localCloses)
            assertEquals(1, service.observerCloseCalls)
            assertEquals(1, service.retiredSessions.size)
        } finally { controllers.remove(controller) }
        assertTrue(CenteralBackgroundService.retryOnForeground(app))
        val retry = requireNotNull(shadowOf(app).nextStartedService)
        val replacement = createService().get()
        replacement.onStartCommand(retry, 0, 1)
        assertNotNull(shadowOf(replacement).getLastForegroundNotification())
        assertEquals(1, replacement.initializationCalls)
    }

    @Test fun rejectedOrdinaryStartRetriesOnceOnForegroundAndNotWhileOwned() {
        val app = RuntimeEnvironment.getApplication()
        val context = RejectingStartContext(app)
        assertFalse(CenteralBackgroundService.start(context))
        assertNull(shadowOf(app).nextStartedService)
        context.rejectStarts = false
        assertTrue(CenteralBackgroundService.retryOnForeground(context))
        val first = requireNotNull(shadowOf(app).nextStartedService)
        assertNull(first.action)
        assertTrue(CenteralBackgroundService.retryOnForeground(context))
        assertNull(shadowOf(app).nextStartedService)
        val service = createService().get()
        service.onStartCommand(first, 0, 1)
        service.emitState(authenticated())
        assertEquals(1, service.initializationCalls)
        assertTrue(CenteralBackgroundService.retryOnForeground(context))
        assertTrue(CenteralBackgroundService.retryOnNotificationPermissionReturn(context))
        assertNull(shadowOf(app).nextStartedService)
        service.postState(failedBootstrap()); idle()
        assertTrue(shadowOf(service).isForegroundStopped())
        assertTrue(CenteralBackgroundService.retryOnForeground(context))
        val second = requireNotNull(shadowOf(app).nextStartedService)
        assertNull(second.action)
        assertTrue(CenteralBackgroundService.retryOnForeground(context))
        assertNull(shadowOf(app).nextStartedService)
        service.onStartCommand(second, 0, 2)
        assertEquals(2, service.initializationCalls)
        assertNotNull(shadowOf(service).getLastForegroundNotification())
    }

    @Test fun bootstrapFailureRemovesForegroundAndAllowsNextStart() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        service.onStartCommand(null, 0, 2)
        assertEquals(listOf(true), service.observerRequests)
        assertEquals(1, service.initializationCalls)
        service.postState(failedBootstrap())
        assertFalse(shadowOf(service).isForegroundStopped())
        idle()
        assertTrue(shadowOf(service).isStoppedBySelf())
        assertEquals(2, shadowOf(service).getStopSelfResultId())
        assertTrue(shadowOf(service).isForegroundStopped())
        assertNull(shadowOf(service).getLastForegroundNotification())
        assertEquals(1, service.observerCloseCalls)
        assertEquals(1, service.retiredSessions.size)
        service.onStartCommand(null, 0, 3)
        service.emitState(AccountOperationState(identity = Identity(false), revision = 3))
        assertEquals(listOf(true, true), service.observerRequests)
        assertEquals(2, service.initializationCalls)
        assertFalse(shadowOf(service).isForegroundStopped())
        assertNotNull(shadowOf(service).getLastForegroundNotification())
    }

    @Test fun coldAuthenticatedObserverListensWithoutAnActivityOrDataSync() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        service.emitState(AccountOperationState(operation = AccountOperation.Bootstrap, revision = 1))
        assertTrue(service.listenCalls.isEmpty())
        assertTrue(service.managedAccountCalls.isEmpty())
        service.emitState(authenticated())
        service.emitState(authenticated().copy(revision = 3))
        assertEquals(listOf(ACCOUNT to 4L), service.listenCalls)
        // The managed owner rechecks the actual Provider generation on each idle observation.
        assertEquals(listOf(ACCOUNT to 4L, ACCOUNT to 4L), service.managedAccountCalls)
        assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING, service.foregroundServiceType)
        assertTrue(service.sessions.single().isActive())
        service.onStartCommand(null, 0, 2)
        assertEquals(1, service.observerRequests.size)
        assertEquals(1, service.sessions.size)
    }

    @Test fun lanOwnerUsesSameForegroundAndExactAccountLifecycle() {
        val first=createService()
        val service=first.get()
        service.onStartCommand(null,0,1)
        service.emitState(authenticated())
        service.emitState(authenticated().copy(operation=AccountOperation.Bootstrap))
        service.emitState(authenticated().copy(accountGeneration=5))
        assertEquals(listOf(ACCOUNT to 4L,null to 4L,ACCOUNT to 5L),service.lanAccounts)
        assertEquals(1,service.lanStarts)
        first.destroy();controllers.remove(first)
        assertEquals(1,service.lanCloses)
        val replacement=createService().get();replacement.onStartCommand(null,0,1)
        service.emitState(authenticated())
        replacement.emitState(authenticated())
        assertEquals(3,service.lanAccounts.size)
        assertEquals(listOf(ACCOUNT to 4L),replacement.lanAccounts)
        assertEquals(0,replacement.lanCloses)
    }

    @Test fun managedAccountObserverRejectsBusyAndDestroyedCallbacks() {
        val previous = createService()
        val old = previous.get()
        old.onStartCommand(null, 0, 1)
        old.emitState(authenticated().copy(operation = AccountOperation.Bootstrap))
        old.emitState(AccountOperationState(identity = Identity(false), accountGeneration = 4, revision = 3))
        assertTrue(old.managedAccountCalls.isEmpty())
        old.postState(authenticated())
        previous.destroy()
        controllers.remove(previous)
        val replacement = createService().get()
        replacement.onStartCommand(null, 0, 1)
        idle()
        assertTrue(old.managedAccountCalls.isEmpty())
        assertTrue(replacement.managedAccountCalls.isEmpty())
        replacement.emitState(authenticated().copy(accountGeneration = 5))
        assertEquals(listOf(ACCOUNT to 5L), replacement.managedAccountCalls)
        assertEquals(1, old.observerCloseCalls)
        assertEquals(1, old.retiredSessions.size)
    }

    @Test fun unrelatedAccountErrorDoesNotBecomeBootstrapFailure() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        service.emitState(authenticated().copy(error = "Previous restore failed", bootstrapError = null))
        assertEquals(listOf(ACCOUNT to 4L), service.listenCalls)
        assertFalse(shadowOf(service).isForegroundStopped())
    }

    @Test fun priorIdentityDoesNotHideActualBootstrapFailure() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        service.emitState(authenticated().copy(error = "startup failed", bootstrapError = "startup failed"))
        assertTrue(service.listenCalls.isEmpty())
        assertTrue(service.managedAccountCalls.isEmpty())
        assertTrue(shadowOf(service).isForegroundStopped())
        assertEquals(1, service.observerCloseCalls)
    }

    @Test fun destroyedObserverCannotRemoveReplacementForeground() {
        val previous = createService()
        val old = previous.get()
        old.onStartCommand(null, 0, 1)
        old.postState(failedBootstrap())
        previous.destroy()
        controllers.remove(previous)
        val replacement = createService().get()
        replacement.onStartCommand(null, 0, 1)
        val notification = shadowOf(replacement).getLastForegroundNotification()
        val id = shadowOf(replacement).getLastForegroundNotificationId()
        idle()
        assertEquals(1, old.observerCloseCalls)
        assertEquals(1, old.retiredSessions.size)
        assertFalse(shadowOf(replacement).isForegroundStopped())
        assertSame(notification, shadowOf(replacement.getSystemService(NotificationManager::class.java)).getNotification(id))
        replacement.emitState(authenticated())
        assertEquals(listOf(ACCOUNT to 4L), replacement.listenCalls)
    }

    @Test fun successfulUiBootstrapAttachesObserverWithoutDuplicatingBootstrap() {
        val service = createService().get()
        service.onStartCommand(readyIntent(), 0, 1)
        assertEquals(listOf(false), service.observerRequests)
        service.emitState(authenticated())
        assertEquals(listOf(ACCOUNT to 4L), service.listenCalls)
        val notification = shadowOf(service).getLastForegroundNotification()
        service.onStartCommand(readyIntent(), 0, 2)
        assertEquals(1, service.initializationCalls)
        assertEquals(1, service.observerRequests.size)
        assertSame(notification, shadowOf(service).getLastForegroundNotification())
    }

    @Test fun missingOrEarlierProcessReadyProofStillRequestsSerializedBootstrap() {
        val ready = readyIntent()
        val missing = Intent(ready).replaceExtras(Bundle())
        val stale = Intent(ready).putExtra("provider_process_generation", "earlier-process")
        val missingRequest = Intent(ready).apply { removeExtra("provider_ready_request") }
        for (intent in listOf(missing, stale, missingRequest)) {
            val controller = createService()
            val service = controller.get()
            service.onStartCommand(intent, Service.START_FLAG_RETRY, 1)
            assertEquals(listOf(true), service.observerRequests)
            assertNotNull(shadowOf(service).getLastForegroundNotification())
            controller.destroy(); controllers.remove(controller)
        }
    }

    @Test fun rejectedStartWaitsForActualForegroundAcknowledgement() {
        val application = RuntimeEnvironment.getApplication()
        val context = RejectingStartContext(application)
        assertFalse(CenteralBackgroundService.providerReady(context))
        assertNull(shadowOf(application).nextStartedService)
        context.rejectStarts = false
        assertTrue(CenteralBackgroundService.retryPendingProviderReady(context))
        val first = requireNotNull(shadowOf(application).nextStartedService)
        assertTrue(CenteralBackgroundService.retryPendingProviderReady(context))
        val duplicate = requireNotNull(shadowOf(application).nextStartedService)
        assertEquals(first.getStringExtra("provider_ready_request"), duplicate.getStringExtra("provider_ready_request"))
        val service = createService().get()
        service.onStartCommand(first, 0, 1)
        assertFalse(CenteralBackgroundService.retryPendingProviderReady(context))
        service.onStartCommand(duplicate, 0, 2)
        assertEquals(listOf(false), service.observerRequests)
    }

    @Test fun foregroundPromotionFailureRetainsReadyRequestForVisibleRetry() {
        val request = readyIntent()
        val failed = createService().get()
        shadowOf(failed).setThrowInStartForeground(IllegalStateException("promotion denied"))
        assertEquals(Service.START_NOT_STICKY, failed.onStartCommand(request, 0, 1))
        assertEquals(0, failed.initializationCalls)
        assertTrue(failed.observerRequests.isEmpty())
        val retry = retryIntent()
        assertEquals(request.getStringExtra("provider_ready_request"), retry.getStringExtra("provider_ready_request"))
        val replacement = createService().get()
        replacement.onStartCommand(retry, 0, 1)
        assertEquals(listOf(false), replacement.observerRequests)
        assertFalse(CenteralBackgroundService.retryPendingProviderReady(RuntimeEnvironment.getApplication()))
    }

    @Test fun olderDeliveryCannotAcknowledgeNewerReadyRequest() {
        val earlier = readyIntent()
        val newer = readyIntent()
        val service = createService().get()
        service.onStartCommand(earlier, 0, 1)
        assertEquals(listOf(true), service.observerRequests)
        assertEquals(0,service.lanReadyCalls)
        val retry = retryIntent()
        assertEquals(newer.getStringExtra("provider_ready_request"), retry.getStringExtra("provider_ready_request"))
        service.onStartCommand(retry, 0, 2)
        assertFalse(CenteralBackgroundService.retryPendingProviderReady(RuntimeEnvironment.getApplication()))
        assertEquals(1, service.observerRequests.size)
        assertEquals(1,service.lanReadyCalls)
    }

    @Test fun equalButDistinctDeliveredTokenAcknowledgesPendingReady() {
        val service = createService().get()
        for (startId in 1..2) {
            val request = readyIntent()
            val token = requireNotNull(request.getStringExtra("provider_ready_request"))
            val delivered = String(token.toCharArray())
            assertNotSame(token, delivered)
            service.onStartCommand(Intent(request).putExtra("provider_ready_request", delivered), 0, startId)
            assertFalse(CenteralBackgroundService.retryPendingProviderReady(RuntimeEnvironment.getApplication()))
        }
        assertEquals(1, service.observerRequests.size)
    }

    @Test fun acknowledgementCannotClearInterleavedNewRequest() {
        val earlier = readyIntent()
        val service = createService().get()
        var newer: Intent? = null
        service.afterInitialization = { newer = readyIntent() }
        service.onStartCommand(earlier, 0, 1)
        val retry = retryIntent()
        assertEquals(requireNotNull(newer).getStringExtra("provider_ready_request"), retry.getStringExtra("provider_ready_request"))
        service.onStartCommand(retry, 0, 2)
        assertFalse(CenteralBackgroundService.retryPendingProviderReady(RuntimeEnvironment.getApplication()))
        assertEquals(1, service.observerRequests.size)
    }

    @Test fun acknowledgedRedeliveryReconcilesAfterServiceRecreation() {
        val request = readyIntent()
        val first = createService()
        first.get().onStartCommand(request, 0, 1)
        first.destroy()
        controllers.remove(first)
        val replacement = createService().get()
        replacement.onStartCommand(request, Service.START_FLAG_RETRY, 1)
        assertEquals(listOf(true), replacement.observerRequests)
    }

    @Test fun dataSyncPromotionAndActualReleaseKeepIncomingListener() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        val session = service.sessions.single()
        val acquired = session.acquireDataSync()
        assertFalse(acquired.isDone)
        idle()
        assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING or ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            service.foregroundServiceType)
        val released = acquired.getNow(null).release()
        assertFalse(released.isDone)
        idle()
        assertTrue(released.isDone)
        assertFalse(released.isCompletedExceptionally)
        assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING, service.foregroundServiceType)
        assertEquals(0, service.observerCloseCalls)
        assertTrue(service.retiredSessions.isEmpty())
        assertTrue(session.isActive())
    }

    @Test fun timeoutClosesObserverAndRejectsAlreadyQueuedPromotion() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        val session = service.sessions.single()
        val pendingPromotion = session.acquireDataSync()
        service.onTimeout(1, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        assertFalse(session.isActive())
        assertEquals(1, service.retiredSessions.size)
        assertEquals(1, service.observerCloseCalls)
        assertTrue(shadowOf(service).isForegroundStopped())
        assertTrue(shadowOf(service).isStoppedBySelf())
        idle()
        assertTrue(pendingPromotion.isCompletedExceptionally)
        service.emitState(authenticated()) // Simulates a callback already queued before unsubscribe.
        assertTrue(service.listenCalls.isEmpty())
        assertTrue(service.managedAccountCalls.isEmpty())
    }

    @Test fun failedDemotionRetiresExactSessionAndDoesNotReportSuccessfulRelease() {
        val service = createService().get()
        service.onStartCommand(null, 0, 1)
        val acquired = service.sessions.single().acquireDataSync()
        idle()
        shadowOf(service).setThrowInStartForeground(IllegalStateException("demotion denied"))
        val released = acquired.getNow(null).release()
        idle()
        assertTrue(released.isCompletedExceptionally)
        assertEquals(1, service.retiredSessions.size)
        assertEquals(1, service.observerCloseCalls)
        assertTrue(shadowOf(service).isForegroundStopped())
        assertFalse(service.sessions.single().isActive())
    }

    @Test fun localIntegrationsFollowExactServiceOwnerAndGeneration() {
        val controller = createService()
        val service = controller.get()
        assertEquals(Service.START_STICKY, service.onStartCommand(null, 0, 1))
        assertEquals(Service.START_STICKY, service.onStartCommand(null, 0, 2))
        assertEquals(listOf(ProviderLocalIntegrationKind.Keyboard, ProviderLocalIntegrationKind.Passwords,
            ProviderLocalIntegrationKind.ResourceWake, ProviderLocalIntegrationKind.MyFmUpload,
            ProviderLocalIntegrationKind.TypedResources, ProviderLocalIntegrationKind.MyFmDemand), service.localStarts)
        val owners = listOf("Keyboard", "Passwords", "ResourceWake", "MyFmUpload",
            "typed-fm", "typed-control", "typed-mail", "typed-keyboard", "MyFmDemand")
        assertEquals(owners, service.localOwners)
        service.emitState(authenticated())
        service.emitState(authenticated().copy(accountGeneration = 5, revision = 3))
        service.emitState(AccountOperationState(identity = Identity(false), accountGeneration = 6, revision = 4))
        val expected = listOf(ACCOUNT to 4L, ACCOUNT to 5L, null to 6L).flatMap { (id, generation) ->
            owners.map { Triple(it, id, generation) }
        }
        assertEquals(expected, service.localAccountChanges)
        assertTrue(service.localCloses.isEmpty())
        controller.destroy(); controllers.remove(controller)
        assertEquals(listOf("Keyboard", "ResourceWake", "MyFmDemand", "typed-keyboard", "typed-mail",
            "typed-control", "typed-fm", "Passwords", "MyFmUpload"), service.localCloses)
        service.emitState(authenticated(), observer = 0) // retired service callback cannot publish again
        assertEquals(expected, service.localAccountChanges)
    }

    @Test fun partialLocalIntegrationStartupClosesAdmittedOwnersExactlyOnce() {
        val controller = createService()
        val service = controller.get()
        service.rejectLocalStart = ProviderLocalIntegrationKind.MyFmUpload
        assertEquals(Service.START_NOT_STICKY, service.onStartCommand(null, 0, 1))
        assertEquals(listOf(ProviderLocalIntegrationKind.Keyboard, ProviderLocalIntegrationKind.Passwords,
            ProviderLocalIntegrationKind.ResourceWake, ProviderLocalIntegrationKind.MyFmUpload), service.localStarts)
        assertEquals(listOf("Keyboard", "Passwords", "ResourceWake"), service.localOwners)
        assertTrue(service.observerRequests.isEmpty())
        assertTrue(service.localAccountChanges.isEmpty())
        assertEquals(listOf("Keyboard", "ResourceWake", "Passwords"), service.localCloses)
        controller.destroy(); controllers.remove(controller)
        assertEquals(listOf("Keyboard", "ResourceWake", "Passwords"), service.localCloses)
    }

    private fun authenticated() = AccountOperationState(identity = Identity(true, ACCOUNT), accountGeneration = 4, revision = 2)
    private fun failedBootstrap() = AccountOperationState(identity = Identity(false), error = "endpoint write failed",
        bootstrapError = "endpoint write failed", accountGeneration = 1, revision = 2)
    private fun idle() = shadowOf(Looper.getMainLooper()).idle()
    private fun createService() = Robolectric.buildService(TestService::class.java).create().also { controllers += it }

    private class RejectingStartContext(base: Context) : ContextWrapper(base) {
        var rejectStarts = true
        override fun startForegroundService(service: Intent): ComponentName? {
            if (rejectStarts) throw IllegalStateException("background start denied")
            return super.startForegroundService(service)
        }
    }
    private fun readyIntent(): Intent {
        val app = RuntimeEnvironment.getApplication()
        assertNull(shadowOf(app).nextStartedService)
        assertTrue(CenteralBackgroundService.providerReady(app))
        return requireNotNull(shadowOf(app).nextStartedService)
    }
    private fun retryIntent(): Intent {
        val app = RuntimeEnvironment.getApplication()
        assertNull(shadowOf(app).nextStartedService)
        assertTrue(CenteralBackgroundService.retryPendingProviderReady(app))
        return requireNotNull(shadowOf(app).nextStartedService)
    }

    open class TestService : CenteralBackgroundService() {
        val observerRequests = mutableListOf<Boolean>()
        var observerCloseCalls = 0
        var initializationCalls = 0
        var lanStarts=0
        var lanCloses=0
        var lanReadyCalls=0
        val lanAccounts=mutableListOf<Pair<String?,Long>>()
        var afterInitialization: (() -> Unit)? = null
        internal val localStarts = mutableListOf<ProviderLocalIntegrationKind>()
        internal val localOwners = mutableListOf<String>()
        internal val localAccountChanges = mutableListOf<Triple<String, String?, Long>>()
        internal val localCloses = mutableListOf<String>()
        internal var rejectLocalStart: ProviderLocalIntegrationKind? = null
        internal val rejectLocalClose = mutableMapOf<String, RuntimeException>()
        internal val sessions = mutableListOf<TransferForegroundSession>()
        internal val retiredSessions = mutableListOf<TransferForegroundSession>()
        val listenCalls = mutableListOf<Pair<String, Long>>()
        val managedAccountCalls = mutableListOf<Pair<String, Long>>()
        private val observers = mutableListOf<(AccountOperationState<Identity>) -> Unit>()
        override fun initializeProvider() { initializationCalls++; afterInitialization?.invoke() }
        internal override fun startLanDiscovery():LanAccountSession {
            lanStarts++
            return object:LanAccountSession {
                override fun accountChanged(account:String?,generation:Long){lanAccounts+=account to generation}
                override fun providerReady(){lanReadyCalls++}
                override fun close(){lanCloses++}
            }
        }
        internal override fun startLocalIntegration(kind: ProviderLocalIntegrationKind): List<ProviderLocalIntegrationSession> {
            localStarts += kind
            check(kind != rejectLocalStart) { "Synthetic local integration startup failed" }
            val labels = if (kind == ProviderLocalIntegrationKind.TypedResources)
                listOf("typed-fm", "typed-control", "typed-mail", "typed-keyboard") else listOf(kind.name)
            return labels.map { label ->
                localOwners += label
                var closed = false
                ProviderLocalIntegrationSession({ account, generation ->
                    check(!closed) { "Account published after local owner retirement" }
                    localAccountChanges += Triple(label, account, generation)
                }, {
                    check(!closed) { "Local owner retired twice" }
                    closed = true
                    localCloses += label
                    rejectLocalClose[label]?.let { throw it }
                })
            }
        }
        internal override fun observeTransferAccount(reconcile: Boolean,
            listener: (AccountOperationState<Identity>) -> Unit): AutoCloseable {
            observerRequests += reconcile
            observers += listener
            return AutoCloseable { observerCloseCalls++ }
        }
        internal override fun announceTransferForeground(session: TransferForegroundSession) { sessions += session }
        internal override fun retireTransferForeground(session: TransferForegroundSession) { retiredSessions += session }
        internal override fun announceManagedAccount(accountId: String, generation: Long) {
            managedAccountCalls += accountId to generation
        }
        internal override fun listenForTransfers(accountId: String, generation: Long): CompletableFuture<Unit> {
            listenCalls += accountId to generation
            return CompletableFuture.completedFuture(Unit)
        }
        internal fun emitState(state: AccountOperationState<Identity>, observer: Int = observers.lastIndex) {
            observers[observer](state)
        }
        internal fun postState(state: AccountOperationState<Identity>, observer: Int = observers.lastIndex) {
            val callback = observers[observer]
            Handler(Looper.getMainLooper()).post { callback(state) }
        }
    }
    companion object { private val ACCOUNT = "a".repeat(64) }
}

internal fun clearPendingProviderReadyForTest() {
    ReflectionHelpers.getStaticField<AtomicReference<String?>>(CenteralBackgroundService::class.java,
        "pendingProviderReady").set(null)
    ReflectionHelpers.getStaticField<AtomicReference<Any?>>(CenteralBackgroundService::class.java,
        "serviceStartOwnership").set(null)
}
