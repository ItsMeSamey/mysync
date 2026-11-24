package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import android.view.Surface
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Recomposer
import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.unit.Density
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
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import java.time.Duration
import java.util.ArrayDeque
import java.util.concurrent.TimeUnit

/** Real Compose layout/actions and the normal closure owner; no native session or transport. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w360dp-h480dp-port-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class BuiltInDesktopFailureLayoutTest {
    @Test
    fun joinedFailureAppearsOnceWithoutVideoAndCanDismissThenChooseAnother() = Fixture().use { f ->
        f.viewer.nextClose.complete(CLOSED.copy(failure = ERROR))
        f.await("joined failed session") { f.model.attempt?.joined == true && f.textCount(ERROR) == 1 }
        f.assertNoVideoOrControlStatus()
        f.assertVisibleButton("Dismiss")
        f.assertVisibleButton("Choose another desktop")
        assertEquals(1, f.viewer.awaitCalls)
        assertEquals(1, f.viewer.startCalls)

        f.click("Dismiss")
        f.await("dismissed banner with retained session failure") {
            f.model.cleanupCompletionError == null && f.textCount("Dismiss") == 0 && f.textCount(ERROR) == 1
        }
        assertNotNull("Dismissing feedback must not navigate or start another session", f.model.attempt)
        assertEquals(1, f.viewer.awaitCalls)
        f.assertNoVideoOrControlStatus()
        f.assertVisibleButton("Choose another desktop")
        f.click("Choose another desktop")
        f.await("normal return to targets") { f.model.attempt == null && f.textCount("Connection route") == 1 }
        assertEquals("Choosing another target must not request it", 1, f.viewer.startCalls)
        assertEquals(0, f.closures.state.value.pending)
    }

    @Test
    fun distinctCompletedCleanupErrorSurvivesBesideSessionFailureUntilDismissed() = Fixture().use { f ->
        f.viewer.nextClose.complete(CLOSED.copy(failure = CLEANUP_ERROR))
        f.await("joined distinct errors") {
            f.model.attempt?.joined == true && f.textCount(ERROR) == 1 && f.textCount(CLEANUP_ERROR) == 1
        }
        f.assertNoVideoOrControlStatus()
        f.click("Dismiss")
        f.await("only the distinct completion banner dismissed") {
            f.model.cleanupCompletionError == null && f.textCount(CLEANUP_ERROR) == 0 && f.textCount(ERROR) == 1
        }
        f.assertVisibleButton("Choose another desktop")
        assertEquals(1, f.viewer.awaitCalls)
        assertEquals(1, f.viewer.startCalls)
    }

    @Test
    fun distinctCleanupFailureKeepsRetryAndWaitsForJoinBeforeReturning() = Fixture().use { f ->
        f.viewer.nextClose.complete(CLOSED.copy(nativeJoined = false, failure = CLEANUP_ERROR))
        f.await("retained failed cleanup") { f.model.cleanupFailed && f.textCount("Retry cleanup") == 1 }
        assertEquals(1, f.textCount(ERROR))
        assertEquals(1, f.textCount(CLEANUP_ERROR))
        assertEquals(0, f.textCount("Dismiss"))
        f.assertNoVideoOrControlStatus()
        f.assertVisibleButton("Retry cleanup")
        f.assertVisibleButton("Close and choose another")

        f.viewer.nextClose = CompletableDeferred()
        f.click("Retry cleanup")
        f.await("explicit retry waiting for ownership closure") { f.viewer.awaitCalls == 2 && !f.model.cleanupFailed }
        f.click("Close and choose another")
        f.await("return held until close completes") { f.model.attempt?.returnAfterClose == true }
        assertEquals(1, f.closures.state.value.pending)
        assertNotNull(f.model.attempt)
        assertFalse(f.model.canRequest)
        f.viewer.nextClose.complete(CLOSED)
        f.await("joined retry returns to targets") { f.model.attempt == null && f.closures.state.value.pending == 0 }
        assertTrue(f.model.canRequest)
        assertEquals(1, f.viewer.startCalls)
        assertEquals(2, f.viewer.awaitCalls)
    }

    private class FailedViewer(override val owner: DesktopStreamOwner) : DesktopViewerController {
        override val state = MutableStateFlow(DesktopViewerState(
            owner = owner, remoteName = "b".repeat(64), phase = DesktopViewerPhase.Failed,
            error = ERROR, requestedRoute = DesktopRoute.ProviderRelay,
        ))
        override val input: DesktopRemoteInput? = null
        var nextClose = CompletableDeferred<DesktopViewerCloseResult>()
        var startCalls = 0
        var awaitCalls = 0
        override fun start(expectedOwner: DesktopStreamOwner) { check(expectedOwner == owner); startCalls++ }
        override fun stop(expectedOwner: DesktopStreamOwner) { check(expectedOwner == owner) }
        override fun updateContext(currentOwner: DesktopStreamOwner?, visible: Boolean, controlGranted: Boolean) = Unit
        override fun attachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) =
            error("A failed viewer must not attach a video surface")
        override fun detachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) = Unit
        override suspend fun awaitStopped(timeoutMillis: Long): DesktopViewerCloseResult {
            awaitCalls++
            return nextClose.await()
        }
    }

    private class Fixture : AutoCloseable {
        private val activity = Robolectric.buildActivity(ComponentActivity::class.java)
        private val wasPaused = ShadowChoreographer.isPaused()
        private val frameDelay = ShadowChoreographer.getFrameDelay()
        private val job = SupervisorJob()
        val closures = DesktopSessionClosureOwner(CoroutineScope(job + Dispatchers.Main.immediate), Dispatchers.Main.immediate)
        private val store = ViewModelStore()
        lateinit var viewer: FailedViewer
        lateinit var model: BuiltInDesktopModel
            private set
        private var host: ComposeView? = null
        private lateinit var decor: View
        private var compositionObserved = false

        init {
            try {
                ShadowChoreographer.setPaused(true)
                ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
                val owner = object : ViewModelStoreOwner { override val viewModelStore = store }
                model = ViewModelProvider(owner, object : ViewModelProvider.Factory {
                    override fun <T : ViewModel> create(modelClass: Class<T>): T {
                        require(modelClass == BuiltInDesktopModel::class.java)
                        @Suppress("UNCHECKED_CAST")
                        return BuiltInDesktopModel(
                            openSession = { _, _ -> error("Layout tests must not open a native session") },
                            closures = closures,
                            createController = { streamOwner, _, _, _ -> FailedViewer(streamOwner).also { viewer = it } },
                        ) as T
                    }
                })[BuiltInDesktopModel::class.java]
                model.bind(ACCOUNT, 1, enabled = true, visible = true)
                model.setHostState(resumed = true, windowFocused = true)
                val target = RemoteDesktopTarget("b".repeat(64), "b".repeat(64))
                model.updateTargets(ACCOUNT, 1, listOf(target), loading = false, error = null)
                model.request(target, ACCOUNT, 1)
                val scene = activity.setup().visible().get()
                decor = scene.window.decorView
                val view = ComposeView(scene).also { host = it }
                scene.setContentView(view)
                view.setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, fontScale = 1.3f)) {
                        MaterialTheme { BuiltInDesktops(model, onOpenPeople = { error("Unexpected People action") }) }
                    }
                }
                await("attached failed desktop layout") { roots(decor).size == 1 && viewer.awaitCalls == 1 }
                compositionObserved = true
            } catch (failure: Throwable) {
                try { close() } catch (cleanupFailure: Throwable) { failure.addSuppressed(cleanupFailure) }
                throw failure
            }
        }

        fun textCount(text: String): Int = nodes().count { hasText(it, text) }
        fun assertNoVideoOrControlStatus() {
            assertEquals(0, textCount("Viewing only"))
            assertEquals(0, textCount("Control paused"))
            assertEquals(0, textCount("Keyboard"))
            assertEquals(0, textCount("Resume control"))
            assertFalse(nodes().any { it.config.contains(SemanticsProperties.ContentDescription) &&
                "Remote desktop video" in it.config[SemanticsProperties.ContentDescription] })
        }
        private fun button(label: String): SemanticsNode = nodes().filter { hasText(it, label) }
            .mapNotNull { initial ->
                var current: SemanticsNode? = initial
                while (current != null) {
                    val node = current
                    if (node.config.contains(SemanticsActions.OnClick)) return@mapNotNull node
                    current = node.parent
                }
                null
            }.distinctBy { it.id }.single()
        fun assertVisibleButton(label: String) {
            val node = button(label)
            val bounds = node.touchBoundsInRoot
            assertFalse("$label must be enabled", node.config.contains(SemanticsProperties.Disabled))
            assertTrue("$label must have a 48dp target: $bounds", bounds.height >= 48f && bounds.width >= 48f)
            val view = roots(decor).single().view
            assertTrue("$label must fit the compact viewport: $bounds in ${view.width}x${view.height}",
                bounds.left >= -0.5f && bounds.top >= -0.5f && bounds.right <= view.width + 0.5f && bounds.bottom <= view.height + 0.5f)
        }
        fun click(label: String) {
            assertVisibleButton(label)
            assertTrue(requireNotNull(button(label).config[SemanticsActions.OnClick].action).invoke())
        }
        fun await(description: String, ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            do {
                // Deliver pending observable writes before advancing this test's frame.
                Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                decor.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 360, 480)
                roots(decor).forEach { it.measureAndLayoutForTest() }
                if (ready()) return
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            val facts = runCatching { failureFacts() }.getOrElse { "Diagnostic unavailable: ${it.javaClass.name}" }
            fail("Timed out waiting for $description; $facts")
        }
        private fun failureFacts(): String = buildString {
            append("viewerPhase=${viewer.state.value.phase}, awaitCalls=${viewer.awaitCalls}, ")
            append("deferredCompleted=${viewer.nextClose.isCompleted}, closure=${closures.state.value}; ")
            append("joined=${model.attempt?.joined}, returning=${model.attempt?.returnAfterClose}, ")
            append("cleanupPending=${model.cleanupPending}, cleanupFailed=${model.cleanupFailed}, canRequest=${model.canRequest}; ")
            append("counts[session=${textCount(ERROR)}, cleanup=${textCount(CLEANUP_ERROR)}, ")
            append("retry=${textCount("Retry cleanup")}, dismiss=${textCount("Dismiss")}]; ")
            val currentRoots = roots(decor)
            append("rootCount=${currentRoots.size}; ")
            append("recomposers=" + runCatching {
                captureFixtureRecomposers().map {
                    "state=${it.currentState.value}, changes=${it.changeCount}, pending=${it.hasPendingWork}"
                }.toString()
            }.getOrElse { "unavailable:${it.javaClass.name}" } + "; ")
            currentRoots.take(2).forEachIndexed { index, root ->
                append("root$index=${root.view.width}x${root.view.height}; ")
                for ((kind, start) in listOf("merged" to root.semanticsOwner.rootSemanticsNode,
                    "unmerged" to root.semanticsOwner.unmergedRootSemanticsNode)) {
                    var remaining = 32
                    fun visit(node: SemanticsNode) {
                        if (remaining-- <= 0) return
                        val text = if (node.config.contains(SemanticsProperties.Text))
                            node.config[SemanticsProperties.Text].joinToString("|") { it.text }.take(160) else ""
                        append("$kind[id=${node.id}, text=$text, bounds=${node.boundsInRoot}, ")
                        append("click=${node.config.contains(SemanticsActions.OnClick)}, ")
                        append("disabled=${node.config.contains(SemanticsProperties.Disabled)}]; ")
                        node.children.forEach(::visit)
                    }
                    visit(start)
                }
            }
        }
        private fun nodes(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            roots(decor).singleOrNull()?.let { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        private fun captureFixtureRecomposers(): List<Recomposer> {
            if (!::decor.isInitialized) return emptyList()
            val currentRoots = roots(decor)
            check(currentRoots.isNotEmpty() || !compositionObserved) {
                "Fixture Compose roots unavailable before Activity close"
            }
            return currentRoots.map { root ->
                var current = root as? View
                var context: Any? = null
                var hops = 0
                while (current != null && hops < 16) {
                    context = current.getTag(androidx.compose.ui.R.id.androidx_compose_ui_view_composition_context)
                    if (context != null || current === decor) break
                    current = current.parent as? View
                    hops++
                }
                check(context is Recomposer) { "Fixture-owned recomposer unavailable before Activity close (hops=$hops)" }
                context
            }.distinct()
        }
        private fun awaitFixtureCompositionShutdown(recomposers: List<Recomposer>, deadline: Long) {
            if (recomposers.isEmpty()) return
            check(System.nanoTime() < deadline) { "Cleanup deadline elapsed before Compose shutdown" }
            do {
                Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                if (recomposers.all { it.currentState.value == Recomposer.State.ShutDown }) return
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            fail("Fixture-owned recomposers did not shut down: ${recomposers.map { it.currentState.value }}")
        }
        override fun close() {
            val failures = ArrayDeque<Throwable>()
            var fixtureRecomposers = emptyList<Recomposer>()
            var compositionCleanupDeadline = 0L
            for (cleanup in listOf<() -> Unit>(
                { fixtureRecomposers = captureFixtureRecomposers() },
                { if (::viewer.isInitialized) {
                    viewer.nextClose.complete(CLOSED)
                    viewer.nextClose = CompletableDeferred(CLOSED)
                } },
                { store.clear() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { closures.retryFailed() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { assertEquals("No owned closure may remain", 0, closures.state.value.pending) },
                { assertTrue("No join coroutine may remain", job.children.none()) },
                { compositionCleanupDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3) },
                { activity.close() },
                { host?.disposeComposition() },
                { awaitFixtureCompositionShutdown(fixtureRecomposers, compositionCleanupDeadline) },
                { job.cancel() },
                { ShadowChoreographer.setFrameDelay(frameDelay) },
                { ShadowChoreographer.setPaused(wasPaused) },
            )) {
                try { cleanup() } catch (failure: Throwable) { failures.add(failure) }
            }
            if (failures.isNotEmpty()) {
                val first = failures.removeFirst()
                failures.forEach(first::addSuppressed)
                throw first
            }
        }
    }

    private companion object {
        val ACCOUNT = "a".repeat(64)
        const val ERROR = "The desktop connection stopped. Reconnect to try again."
        const val CLEANUP_ERROR = "The previous native worker is still closing."
        val CLOSED = DesktopViewerCloseResult(true, true, failure = null, workerJoined = true)
        fun hasText(node: SemanticsNode, text: String): Boolean = node.config.contains(SemanticsProperties.Text) &&
            node.config[SemanticsProperties.Text].any { it.text == text }
        fun roots(view: View): List<ViewRootForTest> = buildList {
            fun visit(current: View) {
                if (current is ViewRootForTest) add(current)
                if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
            }
            visit(view)
        }
    }
}
