package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import android.view.Surface
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import com.smallthingz.centeral.desktop.DesktopRemoteInput
import com.smallthingz.centeral.desktop.DesktopRoute
import com.smallthingz.centeral.desktop.DesktopStreamOwner
import com.smallthingz.centeral.desktop.DesktopViewerCloseResult
import com.smallthingz.centeral.desktop.DesktopViewerController
import com.smallthingz.centeral.desktop.DesktopViewerPhase
import com.smallthingz.centeral.desktop.DesktopViewerState
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import java.util.ArrayDeque
import kotlin.coroutines.CoroutineContext

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE, application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class BuiltInDesktopModelTest {
    @Test
    fun failedCleanupSurvivesClearedModelAndBlocksReplacementUntilExplicitRetry() = Fixture().use { fixture ->
        val first = fixture.model()
        first.model.requestCurrent(TARGET_B)
        val old = fixture.controllers.single()
        old.closeResults.add(CompletableDeferred(DesktopViewerCloseResult(
            nativeJoined = false, decoderJoined = true, workerJoined = false, failure = "Native worker is closing",
        )))

        first.clear()
        fixture.pump()
        assertEquals(1, fixture.closures.state.value.pending)
        assertEquals(1, fixture.closures.state.value.failed)
        assertEquals(1, old.awaitCalls)

        val replacement = fixture.model()
        assertFalse(replacement.model.canRequest)
        replacement.model.requestCurrent(TARGET_B)
        assertEquals(1, fixture.controllers.size)

        old.closeResults.add(CompletableDeferred(CLOSED))
        replacement.model.retryCleanup()
        replacement.model.requestCurrent(TARGET_B)
        assertEquals("Retry must join the old owner before accepting another request", 1, fixture.controllers.size)
        fixture.pump()

        assertEquals(0, fixture.closures.state.value.pending)
        assertTrue(replacement.model.canRequest)
        assertEquals("Successful cleanup must not replay the rejected request", 1, fixture.controllers.size)
        replacement.model.requestCurrent(TARGET_B)
        assertEquals(2, fixture.controllers.size)
        assertNotEquals(old.owner.streamId, fixture.controllers.last().owner.streamId)
        assertEquals(2, old.awaitCalls)
        assertEquals(1, old.maximumConcurrentAwaits)
    }

    @Test
    fun accountSwitchWhileJoinIsPendingRequiresANewRequestFromTheCurrentAccount() = Fixture().use { fixture ->
        val owned = fixture.model()
        owned.model.requestCurrent(TARGET_B)
        val old = fixture.controllers.single()
        val joined = CompletableDeferred<DesktopViewerCloseResult>()
        old.closeResults.add(joined)

        owned.model.bind(ACCOUNT_C, 4, enabled = true, visible = true)
        owned.model.updateTargets(ACCOUNT_C, 4, listOf(TARGET_B), loading = false, error = null)
        fixture.pump()
        assertEquals(1, old.activeAwaits)
        assertNull(owned.model.attempt)
        assertFalse(owned.model.canRequest)
        owned.model.requestCurrent(TARGET_B)
        assertEquals(1, fixture.controllers.size)

        joined.complete(CLOSED)
        fixture.pump()
        assertEquals("Old-account cleanup cannot create a replacement", 1, fixture.controllers.size)
        assertNull(owned.model.attempt)
        assertTrue(owned.model.canRequest)

        owned.model.requestCurrent(TARGET_B)
        val current = fixture.controllers.last()
        assertEquals(ACCOUNT_C, current.owner.accountId)
        assertEquals(4L, current.owner.accountGeneration)
        assertNotEquals(old.owner.streamId, current.owner.streamId)
        assertEquals(1, current.startCalls)
    }

    @Test
    fun everyNativeDecoderAndWorkerJoinMustCompleteBeforeOwnershipIsReleased() = Fixture().use { fixture ->
        val incomplete = listOf(
            DesktopViewerCloseResult(false, true, "native still running", workerJoined = true),
            DesktopViewerCloseResult(true, false, "decoder still running", workerJoined = true),
            DesktopViewerCloseResult(true, true, "worker still running", workerJoined = false),
        )
        incomplete.forEachIndexed { index, result ->
            val controller = fixture.fakeController("join-$index")
            controller.closeResults.add(CompletableDeferred(result))
            val ticket = fixture.closures.request(controller)
            assertSame(ticket, fixture.closures.request(controller))
            fixture.closures.retryFailed()
            fixture.pump()

            assertEquals(1, fixture.closures.state.value.pending)
            assertEquals(1, fixture.closures.state.value.failed)
            assertTrue(ticket.state.value is DesktopCloseState.Failed)
            assertEquals(1, controller.awaitCalls)

            controller.closeResults.add(CompletableDeferred(CLOSED))
            fixture.closures.retryFailed()
            fixture.closures.retryFailed()
            fixture.pump()
            assertEquals(0, fixture.closures.state.value.pending)
            assertEquals(0, fixture.closures.state.value.failed)
            assertTrue(ticket.state.value is DesktopCloseState.Closed)
            assertEquals(2, controller.awaitCalls)
            assertEquals(1, controller.maximumConcurrentAwaits)
        }
    }

    @Test
    fun joinedFailureReleasesOwnershipButKeepsItsMessageUntilDismissed() = Fixture().use { fixture ->
        val owned = fixture.model()
        owned.model.requestCurrent(TARGET_B)
        val controller = fixture.controllers.single()
        controller.closeResults.add(CompletableDeferred(CLOSED.copy(failure = "The remote desktop ended unexpectedly")))

        owned.model.backToTargets()
        fixture.pump()

        assertNull(owned.model.attempt)
        assertTrue(owned.model.canRequest)
        assertEquals(0, fixture.closures.state.value.pending)
        assertEquals(0, fixture.closures.state.value.failed)
        assertEquals("The remote desktop ended unexpectedly", owned.model.cleanupCompletionError)

        owned.model.dismissCleanupCompletionError()
        fixture.pump()
        assertNull(owned.model.cleanupCompletionError)
        owned.model.requestCurrent(TARGET_B)
        assertEquals(2, fixture.controllers.size)
    }

    @Test
    fun hiddenRouteAndLostWindowFocusPauseTheSameAttemptWithoutRestartingIt() = Fixture().use { fixture ->
        val owned = fixture.model()
        owned.model.requestCurrent(TARGET_B)
        val controller = fixture.controllers.single()
        val attempt = requireNotNull(owned.model.attempt)
        assertEquals(ContextRecord(controller.owner, true, true), controller.contexts.last())

        owned.model.bind(ACCOUNT_A, 1, enabled = true, visible = false)
        assertSame(attempt.controller, owned.model.attempt?.controller)
        assertEquals(ContextRecord(controller.owner, false, true), controller.contexts.last())
        owned.model.setHostState(resumed = false, windowFocused = false)
        owned.model.bind(ACCOUNT_A, 1, enabled = true, visible = true)
        assertFalse(owned.model.sceneVisible)
        owned.model.setHostState(resumed = true, windowFocused = false)
        assertFalse(controller.contexts.last().visible)
        owned.model.setHostState(resumed = true, windowFocused = true)
        assertTrue(owned.model.sceneVisible)
        assertEquals(ContextRecord(controller.owner, true, true), controller.contexts.last())

        assertEquals(1, controller.startCalls)
        assertEquals(0, controller.stopCalls)
        assertEquals(0, controller.awaitCalls)
        assertSame(attempt.controller, owned.model.attempt?.controller)
    }

    @Test
    fun staleDiscoveryCannotReplaceCurrentTargetsAndLinkedDevicesRemainDistinct() = Fixture().use { fixture ->
        val owned = fixture.model(account = ACCOUNT_A, generation = 9)
        val laptop = RemoteDesktopTarget(ACCOUNT_A, "Laptop", "device-laptop")
        val workstation = RemoteDesktopTarget(ACCOUNT_A, "Workstation", "device-workstation")
        owned.model.updateTargets(
            ACCOUNT_A, 9,
            listOf(
                RemoteDesktopTarget(ACCOUNT_A, "Unspecified own account"),
                laptop, workstation, laptop.copy(displayName = "Duplicate laptop"), TARGET_B,
                RemoteDesktopTarget("", "Missing account"),
            ),
            loading = false, error = null,
        )
        assertEquals(listOf(laptop, workstation, TARGET_B), owned.model.targets)

        owned.model.updateTargets(ACCOUNT_A, 8, emptyList(), loading = true, error = "stale generation")
        owned.model.updateTargets(ACCOUNT_C, 9, emptyList(), loading = true, error = "different account")
        assertEquals(listOf(laptop, workstation, TARGET_B), owned.model.targets)
        assertFalse(owned.model.loading)
        assertNull(owned.model.providerError)

        owned.model.requestCurrent(laptop.copy(deviceId = "not-a-listed-device"))
        assertTrue(fixture.controllers.isEmpty())
        owned.model.requestCurrent(workstation)
        assertEquals(workstation, fixture.controllers.single().target)
        assertEquals(ACCOUNT_A, fixture.controllers.single().owner.accountId)
        assertEquals(9L, fixture.controllers.single().owner.accountGeneration)
    }

    @Test
    fun requestedRouteIsImmutableUntilEveryJoinFinishesAndTheNextRequestGetsANewOwner() = Fixture().use { fixture ->
        val owned = fixture.model()
        assertEquals(DesktopRoute.Direct, owned.model.selectedRoute)
        assertTrue(owned.model.canChooseRoute)
        owned.model.selectCurrentRoute(DesktopRoute.ProviderRelay)
        owned.model.requestCurrent(TARGET_B)
        val old = fixture.controllers.single()
        val originalOwner = old.owner
        assertEquals(DesktopRoute.ProviderRelay, old.route)
        assertEquals(DesktopRoute.ProviderRelay, old.state.value.requestedRoute)
        assertEquals(DesktopRoute.ProviderRelay, owned.model.attempt?.route)

        owned.model.selectCurrentRoute(DesktopRoute.Direct)
        assertFalse(owned.model.canChooseRoute)
        assertEquals(DesktopRoute.ProviderRelay, owned.model.selectedRoute)
        val firstJoin = CompletableDeferred<DesktopViewerCloseResult>()
        old.closeResults.add(firstJoin)
        owned.model.backToTargets()
        fixture.pump()
        assertEquals(1, old.activeAwaits)
        owned.model.selectCurrentRoute(DesktopRoute.Direct)
        owned.model.requestCurrent(TARGET_B)
        assertEquals(DesktopRoute.ProviderRelay, owned.model.selectedRoute)
        assertEquals(1, fixture.controllers.size)

        firstJoin.complete(CLOSED.copy(workerJoined = false, failure = "Desktop worker is still closing"))
        fixture.pump()
        assertEquals(1, fixture.closures.state.value.failed)
        owned.model.selectCurrentRoute(DesktopRoute.Direct)
        assertFalse(owned.model.canChooseRoute)
        assertEquals(DesktopRoute.ProviderRelay, owned.model.selectedRoute)
        assertEquals(DesktopRoute.ProviderRelay, old.state.value.requestedRoute)

        old.closeResults.add(CompletableDeferred(CLOSED))
        owned.model.retryCleanup()
        fixture.pump()
        assertNull(owned.model.attempt)
        assertTrue(owned.model.canChooseRoute)
        assertEquals("Closing must not switch routes or reopen the session", 1, fixture.controllers.size)
        owned.model.selectCurrentRoute(DesktopRoute.Direct)
        owned.model.requestCurrent(TARGET_B)
        val next = fixture.controllers.last()
        assertEquals(DesktopRoute.Direct, next.route)
        assertEquals(DesktopRoute.Direct, next.state.value.requestedRoute)
        assertEquals(DesktopRoute.Direct, owned.model.attempt?.route)
        assertNotEquals(originalOwner.streamId, next.owner.streamId)
        assertTrue(next.owner.streamGeneration > originalOwner.streamGeneration)
        assertEquals(1, old.startCalls)
        assertEquals(1, next.startCalls)
    }

    @Test
    fun accountChangeResetsRouteAndRejectsStaleTargetUntilCurrentCleanupFinishes() = Fixture().use { fixture ->
        val owned = fixture.model()
        owned.model.selectCurrentRoute(DesktopRoute.ProviderRelay)
        owned.model.requestCurrent(TARGET_B)
        val old = fixture.controllers.single()
        val joined = CompletableDeferred<DesktopViewerCloseResult>()
        old.closeResults.add(joined)
        val currentTarget = RemoteDesktopTarget("d".repeat(64), "Current desktop", "current-device")

        owned.model.bind(ACCOUNT_C, 4, enabled = true, visible = true)
        owned.model.updateTargets(ACCOUNT_C, 4, listOf(currentTarget), loading = false, error = null)
        owned.model.updateTargets(ACCOUNT_A, 1, listOf(TARGET_B), loading = false, error = null)
        fixture.pump()
        assertEquals(DesktopRoute.Direct, owned.model.selectedRoute)
        assertEquals(DesktopRoute.ProviderRelay, old.route)
        assertEquals(listOf(currentTarget), owned.model.targets)
        assertFalse(owned.model.canChooseRoute)
        owned.model.selectCurrentRoute(DesktopRoute.ProviderRelay)
        owned.model.requestCurrent(TARGET_B)
        owned.model.requestCurrent(currentTarget)
        assertEquals(DesktopRoute.Direct, owned.model.selectedRoute)
        assertEquals(1, fixture.controllers.size)

        joined.complete(CLOSED)
        fixture.pump()
        assertNull(owned.model.attempt)
        assertTrue(owned.model.canChooseRoute)
        assertEquals(1, fixture.controllers.size)
        owned.model.requestCurrent(TARGET_B)
        assertEquals("An absent old-account target must stay rejected", 1, fixture.controllers.size)
        owned.model.requestCurrent(currentTarget)
        val current = fixture.controllers.last()
        assertEquals(ACCOUNT_C, current.owner.accountId)
        assertEquals(4L, current.owner.accountGeneration)
        assertEquals(currentTarget, current.target)
        assertEquals(DesktopRoute.Direct, current.route)
        assertEquals(DesktopRoute.Direct, current.state.value.requestedRoute)
        assertNotEquals(old.owner.streamId, current.owner.streamId)
    }


    @Test
    fun staleCallbacksCannotChooseRouteOrStartSameTargetAfterAccountOrGenerationChange() = Fixture().use { fixture ->
        val owned = fixture.model()
        val firstAccount = owned.model.accountId
        val firstGeneration = owned.model.accountGeneration
        val oldAccountRoute = { owned.model.selectRoute(DesktopRoute.ProviderRelay, firstAccount, firstGeneration) }
        val oldAccountRequest = { owned.model.request(TARGET_B, firstAccount, firstGeneration) }

        owned.model.bind(ACCOUNT_C, 1, enabled = true, visible = true)
        owned.model.updateTargets(ACCOUNT_C, 1, listOf(TARGET_B), loading = false, error = null)
        assertTrue(owned.model.canRequest)
        oldAccountRoute()
        oldAccountRequest()
        assertEquals("A previous account's callback cannot change the route", DesktopRoute.Direct, owned.model.selectedRoute)
        assertTrue("The same listed target must not make an old-account callback current", fixture.controllers.isEmpty())

        val currentAccount = owned.model.accountId
        val oldGeneration = owned.model.accountGeneration
        val oldGenerationRoute = { owned.model.selectRoute(DesktopRoute.ProviderRelay, currentAccount, oldGeneration) }
        val oldGenerationRequest = { owned.model.request(TARGET_B, currentAccount, oldGeneration) }
        owned.model.bind(ACCOUNT_C, 2, enabled = true, visible = true)
        owned.model.updateTargets(ACCOUNT_C, 2, listOf(TARGET_B), loading = false, error = null)
        assertTrue(owned.model.canRequest)
        oldGenerationRoute()
        oldGenerationRequest()
        assertEquals("A previous generation's callback cannot change the route", DesktopRoute.Direct, owned.model.selectedRoute)
        assertTrue("The same account and target must not make an old generation current", fixture.controllers.isEmpty())

        owned.model.selectCurrentRoute(DesktopRoute.ProviderRelay)
        owned.model.requestCurrent(TARGET_B)
        val current = fixture.controllers.single()
        assertEquals(ACCOUNT_C, current.owner.accountId)
        assertEquals(2L, current.owner.accountGeneration)
        assertEquals(DesktopRoute.ProviderRelay, current.route)
        assertEquals(1, current.startCalls)
    }

    private fun BuiltInDesktopModel.requestCurrent(target: RemoteDesktopTarget) =
        request(target, accountId, accountGeneration)

    private fun BuiltInDesktopModel.selectCurrentRoute(route: DesktopRoute) =
        selectRoute(route, accountId, accountGeneration)

    private data class ContextRecord(
        val owner: DesktopStreamOwner?,
        val visible: Boolean,
        val controlGranted: Boolean,
    )

    private class FakeController(
        override val owner: DesktopStreamOwner,
        val target: RemoteDesktopTarget,
        val route: DesktopRoute = DesktopRoute.Direct,
    ) : DesktopViewerController {
        private val mutableState = MutableStateFlow(DesktopViewerState(
            owner, target.displayName, controlGranted = true, requestedRoute = route,
        ))
        override val state: StateFlow<DesktopViewerState> = mutableState
        override val input: DesktopRemoteInput? = null
        val contexts = mutableListOf<ContextRecord>()
        val closeResults = ArrayDeque<CompletableDeferred<DesktopViewerCloseResult>>()
        private val waiting = mutableListOf<CompletableDeferred<DesktopViewerCloseResult>>()
        var startCalls = 0
        var stopCalls = 0
        var awaitCalls = 0
        var activeAwaits = 0
        var maximumConcurrentAwaits = 0
        private var stopped = false

        override fun start(expectedOwner: DesktopStreamOwner) {
            check(expectedOwner == owner)
            startCalls++
            mutableState.value = mutableState.value.copy(phase = DesktopViewerPhase.Playing)
        }

        override fun updateContext(currentOwner: DesktopStreamOwner?, visible: Boolean, controlGranted: Boolean) {
            contexts += ContextRecord(currentOwner, visible, controlGranted)
        }

        override fun stop(expectedOwner: DesktopStreamOwner) {
            check(expectedOwner == owner)
            stopCalls++
            if (!stopped) {
                stopped = true
                mutableState.value = mutableState.value.copy(phase = DesktopViewerPhase.Stopping)
            }
        }

        override fun attachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) =
            error("Model ownership tests must not attach a native Surface")

        override fun detachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) =
            error("Model ownership tests must not detach a native Surface")

        override suspend fun awaitStopped(timeoutMillis: Long): DesktopViewerCloseResult {
            check(timeoutMillis > 0)
            awaitCalls++
            activeAwaits++
            maximumConcurrentAwaits = maxOf(maximumConcurrentAwaits, activeAwaits)
            val result = closeResults.pollFirst() ?: CompletableDeferred(CLOSED)
            waiting += result
            return try {
                result.await().also { closed ->
                    mutableState.value = mutableState.value.copy(
                        phase = if (closed.nativeJoined && closed.decoderJoined && closed.workerJoined)
                            DesktopViewerPhase.Stopped else DesktopViewerPhase.Failed,
                        error = closed.failure,
                    )
                }
            } finally {
                waiting.remove(result)
                activeAwaits--
            }
        }

        fun releaseTestJoins() {
            closeResults.clear()
            waiting.toList().forEach { it.complete(CLOSED) }
        }
    }

    private class QueuedDispatcher : CoroutineDispatcher() {
        private val tasks = ArrayDeque<Runnable>()
        override fun dispatch(context: CoroutineContext, block: Runnable) {
            tasks.addLast(block)
        }

        fun drain(): Boolean {
            var worked = false
            var count = 0
            while (tasks.isNotEmpty()) {
                check(++count <= 1_000) { "Owned test queue did not settle" }
                worked = true
                tasks.removeFirst().run()
            }
            return worked
        }
    }

    private class OwnedModel(
        val model: BuiltInDesktopModel,
        private val store: ViewModelStore,
    ) {
        private var cleared = false
        fun clear() {
            if (!cleared) {
                cleared = true
                store.clear()
            }
        }
    }

    private class Fixture : AutoCloseable {
        private val dispatcher = QueuedDispatcher()
        private val job = SupervisorJob()
        private val scope = CoroutineScope(job + dispatcher)
        val closures = DesktopSessionClosureOwner(scope, dispatcher)
        val controllers = mutableListOf<FakeController>()
        private val models = mutableListOf<OwnedModel>()

        fun model(account: String = ACCOUNT_A, generation: Long = 1): OwnedModel {
            val store = ViewModelStore()
            val owner = object : ViewModelStoreOwner {
                override val viewModelStore = store
            }
            val factory = object : ViewModelProvider.Factory {
                override fun <T : ViewModel> create(modelClass: Class<T>): T {
                    require(modelClass == BuiltInDesktopModel::class.java)
                    val model = BuiltInDesktopModel(
                        openSession = { _, _ -> error("Ownership tests must not invoke JNI or open a desktop") },
                        closures = closures,
                        createController = { streamOwner, target, route, _ ->
                            FakeController(streamOwner, target, route).also { controllers += it }
                        },
                    )
                    @Suppress("UNCHECKED_CAST")
                    return model as T
                }
            }
            val model = ViewModelProvider(owner, factory)[BuiltInDesktopModel::class.java]
            val owned = OwnedModel(model, store).also { models += it }
            model.bind(account, generation, enabled = true, visible = true)
            model.setHostState(resumed = true, windowFocused = true)
            model.updateTargets(account, generation, listOf(TARGET_B), loading = false, error = null)
            pump()
            return owned
        }

        fun fakeController(id: String): FakeController =
            FakeController(DesktopStreamOwner(ACCOUNT_A, 1, id, 1), TARGET_B)
                .also { controllers += it }

        fun pump() {
            repeat(32) {
                shadowOf(Looper.getMainLooper()).idle()
                val worked = dispatcher.drain()
                shadowOf(Looper.getMainLooper()).idle()
                if (!dispatcher.drain() && !worked) return
            }
            error("Owned model callbacks did not settle")
        }

        override fun close() {
            try {
                models.forEach(OwnedModel::clear)
                controllers.forEach(FakeController::releaseTestJoins)
                pump()
                closures.retryFailed()
                pump()
                assertEquals("Every owned fake close obligation must be drained", 0, closures.state.value.pending)
                assertTrue("No owned join coroutine may remain", job.children.none())
                controllers.forEach {
                    assertEquals("Fake join must complete", 0, it.activeAwaits)
                    assertTrue("At most one join owns a controller", it.maximumConcurrentAwaits <= 1)
                }
            } finally {
                job.cancel()
                shadowOf(Looper.getMainLooper()).idle()
                dispatcher.drain()
            }
        }
    }

    private companion object {
        val ACCOUNT_A = "a".repeat(64)
        val ACCOUNT_C = "c".repeat(64)
        val TARGET_B = RemoteDesktopTarget("b".repeat(64), "Test desktop")
        val CLOSED = DesktopViewerCloseResult(
            nativeJoined = true, decoderJoined = true, failure = null, workerJoined = true,
        )
    }
}
