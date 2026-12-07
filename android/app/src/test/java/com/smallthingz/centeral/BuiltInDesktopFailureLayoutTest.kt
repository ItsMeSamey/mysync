package com.smallthingz.centeral

import android.app.Application
import android.graphics.Rect
import android.os.Looper
import android.view.Surface
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.ComponentActivity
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
import com.smallthingz.centeral.desktop.DesktopWorkspace
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView
import java.time.Duration
import java.util.ArrayDeque
import java.util.concurrent.TimeUnit

/** Exercises the mounted native desktop layout and its actions with the normal closure owner. */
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
        private val activity by lazy { Robolectric.buildActivity(ComponentActivity::class.java) }
        private val wasPaused = ShadowChoreographer.isPaused()
        private val frameDelay = ShadowChoreographer.getFrameDelay()
        private val job = SupervisorJob()
        val closures = DesktopSessionClosureOwner(CoroutineScope(job + Dispatchers.Main.immediate), Dispatchers.Main.immediate)
        private val store = ViewModelStore()
        lateinit var viewer: FailedViewer
        lateinit var model: BuiltInDesktopModel
            private set
        private val originalFontScale = RuntimeEnvironment.getFontScale()
        private lateinit var ui: CenteralNativeUi
        private lateinit var host: BuiltInDesktops
        private lateinit var decor: View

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
                RuntimeEnvironment.setFontScale(1.3f)
                val scene = activity.setup().visible().get()
                decor = scene.window.decorView
                ui = CenteralNativeUi(scene, dark = false)
                host = BuiltInDesktops(ui, model) { error("Unexpected People action") }
                scene.setContentView(host)
                ui.bindWindow(host)
                await("attached failed desktop layout") {
                    host.isAttachedToWindow && host.isLaidOut &&
                        shownViews().count { it is DesktopWorkspace } == 1 && viewer.awaitCalls == 1
                }
            } catch (failure: Throwable) {
                try { close() } catch (cleanupFailure: Throwable) { failure.addSuppressed(cleanupFailure) }
                throw failure
            }
        }

        private fun shownViews(): List<View> = buildList {
            fun visit(view: View) {
                if (view.visibility != View.VISIBLE) return
                add(view)
                if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
            }
            visit(host)
        }

        fun textCount(text: String): Int = shownViews().filterIsInstance<ParagraphView>().count { it.getText() == text }

        fun assertNoVideoOrControlStatus() {
            assertEquals(0, textCount("Viewing only"))
            assertEquals(0, textCount("Control paused"))
            assertEquals(0, textCount("Keyboard"))
            assertEquals(0, textCount("Resume control"))
            assertFalse(shownViews().any { it.contentDescription == "Remote desktop video" })
        }

        private fun button(label: String): NativeMaterialButtonView =
            shownViews().filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == label }

        fun assertVisibleButton(label: String) {
            val button = button(label)
            val node = requireNotNull(button.createAccessibilityNodeInfo())
            assertTrue("$label must be enabled", node.isEnabled)
            assertTrue("$label must expose its click action",
                node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
            val target = button.parent as NativeButtonTouchTarget
            val bounds = Rect()
            val viewport = Rect()
            assertTrue("$label must be visible", target.getGlobalVisibleRect(bounds))
            assertTrue(host.getGlobalVisibleRect(viewport))
            val minimum = 48 * host.resources.displayMetrics.density
            assertTrue("$label must have a 48dp target: $bounds", bounds.height() >= minimum && bounds.width() >= minimum)
            assertTrue("$label must fit the compact viewport: $bounds in $viewport",
                viewport.contains(bounds) && bounds.width() == target.width && bounds.height() == target.height)
        }

        fun click(label: String) {
            assertVisibleButton(label)
            assertTrue(button(label).performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        }

        fun await(description: String, ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            do {
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                decor.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 360, 480)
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
            append("attached=${host.isAttachedToWindow}, viewport=${host.width}x${host.height}; ")
            for (view in shownViews().take(64)) {
                val bounds = Rect()
                view.getGlobalVisibleRect(bounds)
                val text = (view as? ParagraphView)?.getText().orEmpty().take(160)
                append("${view.javaClass.simpleName}[text=$text, bounds=$bounds, enabled=${view.isEnabled}]; ")
            }
        }

        private fun awaitUiShutdown(deadline: Long) {
            if (!::ui.isInitialized) return
            val owner = requireNotNull(ui.scope.coroutineContext[Job])
            check(System.nanoTime() < deadline) { "Cleanup deadline elapsed before native UI shutdown" }
            fun attached() = ::host.isInitialized && host.isAttachedToWindow
            while ((!owner.isCompleted || attached()) && System.nanoTime() < deadline) {
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                Thread.sleep(2)
            }
            assertTrue("Fixture-owned UI scope must shut down", owner.isCancelled && owner.isCompleted)
            assertFalse("Desktop host must detach", attached())
        }

        override fun close() {
            val failures = ArrayDeque<Throwable>()
            var shutdownDeadline = 0L
            for (cleanup in listOf<() -> Unit>(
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
                { shutdownDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3) },
                { activity.close() },
                { if (::ui.isInitialized) ui.close() },
                { awaitUiShutdown(shutdownDeadline) },
                { job.cancel() },
                { ShadowChoreographer.setFrameDelay(frameDelay) },
                { ShadowChoreographer.setPaused(wasPaused) },
                { RuntimeEnvironment.setFontScale(originalFontScale) },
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
    }
}
