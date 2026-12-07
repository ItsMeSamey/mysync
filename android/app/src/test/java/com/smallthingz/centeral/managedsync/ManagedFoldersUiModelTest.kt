package com.smallthingz.centeral.managedsync

import com.smallthingz.centeralsync.ManagedFolderRunProgress

import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.children
import androidx.test.platform.app.InstrumentationRegistry
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.robolectric.RuntimeEnvironment
import smallthingz.ui.geometry.Offset
import smallthingz.ui.geometry.Rect
import smallthingz.ui.graphics.toArgb
import smallthingz.ui.text.Paragraph
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.IntSize
import android.app.Application
import android.net.Uri
import com.smallthingz.centeralsync.ManagedFolderEngineBinding
import com.smallthingz.centeralsync.ManagedPreservedCopies
import com.smallthingz.centeralsync.ManagedPreservedCopy
import com.smallthingz.centeralsync.SyncMode
import java.util.ArrayDeque
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Real retained model/coroutines; only Provider/SAF boundary is fake. No clocks, sleeps or native calls. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class ManagedFoldersUiModelTest {
    @Test fun failedPeerInventoryIsNotAConfirmedEmptyList() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.failPeerInventory = true
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        val failed = checkNotNull(f.model.state.value.peerReview)
        assertFalse(failed.loading)
        assertFalse(failed.inventoryResolved)
        assertTrue(failed.candidates.isEmpty())
        assertNotNull(failed.error)
        f.gateway.failPeerInventory = false
        f.gateway.peerCandidates = emptyList()
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        val empty = checkNotNull(f.model.state.value.peerReview)
        assertFalse(empty.loading)
        assertTrue(empty.inventoryResolved)
        assertTrue(empty.candidates.isEmpty())
        assertNull(empty.error)
        assertEquals(0, f.gateway.peerChecks.size)
    }

    @Test fun explicitlyCheckedPeerReportsStayWithExactTargets() = fixture { f ->
        val active = activeRow()
        val second = PEER.copy(deviceId = "b".repeat(64))
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        f.gateway.peerCandidates = listOf(ManagedPeerCandidate(PEER, "Work laptop", false), ManagedPeerCandidate(second, "Home laptop", false))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.state.value.peerReview!!.lastReports.isEmpty())
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        f.gateway.peerChecks.single().finish(ManagedPeerStatus.ReportedRunning); f.queue.drain()
        val firstResult = checkNotNull(f.model.state.value.peerReview!!.lastReports[PEER])
        assertEquals(ManagedPeerStatus.ReportedRunning, firstResult.status)
        assertTrue(f.model.selectPeer(second)); assertTrue(f.model.checkPeer()); f.queue.drain()
        f.gateway.peerChecks.last().finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER))
        val overview = f.model.state.value.peerReview!!.lastReports
        assertEquals(firstResult, overview[PEER])
        assertEquals(ManagedPeerStatus.ReportedCompleted, overview[second]?.status)
        assertEquals(2, f.gateway.peerChecks.size)
        val replacement = f.gateway.peerCandidates.first().let { it.copy(target = it.target.copy(generation = it.target.generation + 1)) }
        f.gateway.peerCandidates = listOf(replacement, f.gateway.peerCandidates.last())
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertEquals(setOf(second), f.model.state.value.peerReview!!.lastReports.keys)
        assertNull(f.model.state.value.peerReview!!.selected)
        assertEquals(2, f.gateway.peerChecks.size)
        f.model.bind(OWNER.copy(accountGeneration = OWNER.accountGeneration + 1)); f.queue.drain()
        assertNull(f.model.state.value.peerReview)
    }

    @Test fun deviceReportNeverGatesFolderActionsOrOverwritesTheirIndependentResult() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        for ((index, action) in listOf(ManagedFolderAction.Sync, ManagedFolderAction.Pause).withIndex()) {
            assertTrue(f.model.showPeerReports(active)); f.queue.drain()
            assertNull(f.model.state.value.peerReview!!.selected)
            assertTrue(f.model.selectPeer(PEER))
            assertTrue(f.model.checkPeer()); f.queue.drain()
            val original = f.gateway.peerChecks.last()
            assertTrue(f.model.state.value.peerPending)
            assertFalse(f.model.state.value.busy)
            val dataGate = CompletableDeferred<Unit>(); f.gateway.actionGate = dataGate
            assertTrue(f.model.act(active, action)); f.queue.drain()
            assertEquals(index + 1, f.gateway.actions)
            assertTrue(original.cancellations > 0)
            assertTrue(f.model.state.value.busy)
            assertTrue(f.model.state.value.peerPending)
            if (index == 0) {
                original.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
                assertFalse(f.model.state.value.peerPending)
                assertTrue(f.model.state.value.busy)
                assertNull(f.model.state.value.peerReview?.receipt)
                dataGate.complete(Unit); f.queue.drain()
            } else {
                dataGate.complete(Unit); f.queue.drain()
                assertFalse(f.model.state.value.busy)
                assertTrue(f.model.state.value.peerPending)
                original.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
            }
            assertEquals("Done", f.model.state.value.notice)
            assertNull(f.model.state.value.error)
            assertEquals(listOf(active), f.model.state.value.folders)
            assertFalse(f.model.state.value.peerPending)
        }
        f.gateway.actionGate = null
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val retained = f.gateway.peerChecks.last()
        val count = f.gateway.peerChecks.size
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(0, retained.cancellations)
        assertEquals(count, f.gateway.peerChecks.size)
        retained.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertEquals(ManagedPeerStatus.ReportedCompleted, f.model.state.value.peerReview!!.receipt!!.status)
        assertEquals(2, f.gateway.actions)
        assertEquals(0, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
    }

    @Test fun deviceReportRetainsOriginalThroughHideRebindAndUnknownOutcomeWithoutReplay() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val first = f.gateway.peerChecks.single()
        f.model.hidePeerReports(); f.queue.drain()
        assertTrue(first.cancellations > 0)
        assertTrue(f.model.state.value.peerPending)
        assertNull(f.model.state.value.peerReview)
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertFalse(f.model.checkPeer())
        assertEquals(1, f.gateway.peerChecks.size)
        first.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertFalse(f.model.state.value.peerPending)
        assertNull(f.model.state.value.peerReview?.receipt)
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val old = f.gateway.peerChecks.last()
        val replacement = BINDING.copy(accountGeneration = 2, nonce = "2".repeat(32))
        f.gateway.actual = replacement
        f.model.bind(OWNER.copy(accountGeneration = 2))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.peerPending)
        old.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertNull(f.model.state.value.peerReview)
        assertEquals(replacement, f.model.state.value.binding)
        assertEquals(listOf(active), f.model.state.value.folders)
        f.gateway.losePeerOutcome = true
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val uncertain = f.gateway.peerChecks.last()
        assertTrue(f.model.state.value.peerPending)
        assertTrue(f.model.state.value.peerNeedsReconcile)
        assertFalse(f.model.checkPeer())
        assertTrue(f.model.reconcilePeerCheck()); f.queue.drain()
        assertTrue(f.model.state.value.peerPending)
        uncertain.finish(ManagedPeerStatus.Unavailable)
        assertTrue(f.model.reconcilePeerCheck()); f.queue.drain()
        assertFalse(f.model.state.value.peerPending)
        assertFalse(f.model.state.value.peerNeedsReconcile)
        assertEquals(3, f.gateway.peerChecks.size)
        assertEquals(2, uncertain.reconciliations)
        val cached = checkNotNull(f.model.state.value.peerReview?.receipt).copy(receiptAgeMs = 60_000, observedAtElapsedRealtimeMs = 1_000)
        assertEquals(1_000_000L - 65_000L, managedPeerCheckedAt(cached, 6_000, 1_000_000))
        assertNull(managedPeerCheckedAt(cached, 999, 1_000_000))
        assertNull(managedPeerCheckedAt(cached.copy(receiptAgeMs = Long.MAX_VALUE), 6_000, 1_000_000))
        assertEquals(0, f.gateway.actions)

        val metrics = JSONArray().put(JSONObject().put("account_public_key", "8".repeat(64))
            .put("device_id", "4".repeat(64)).put("generation", 4))
            .put(JSONObject().put("account_public_key", "9".repeat(64)).put("device_id", "5".repeat(64)).put("generation", 5))
        val people = JSONArray().put(JSONObject().put("public_key", "8".repeat(64)).put("display_name", "Alex").put("status", "connected"))
            .put(JSONObject().put("public_key", "9".repeat(64)).put("display_name", "Alex").put("status", "connected"))
        val ambiguous = managedPeerCandidates(ACCOUNT, metrics, JSONArray(), people)
        assertEquals(2, ambiguous.size)
        assertTrue(ambiguous.all { it.name == "Alex's device" && it.needsIdentity })
        f.gateway.peerCandidates = ambiguous
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertNull(f.model.state.value.peerReview!!.selected)
        assertFalse(f.model.selectPeer(ambiguous.first().target))
        f.model.peerDetails(true)
        assertTrue(f.model.selectPeer(ambiguous.first().target))
    }

    @Test fun callerStoppingObservationDisablesSyncAndSurvivesAnOmittedPageWithoutChangingSavedRow() = fixture { f ->
        val active = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 1)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        val stopping = ManagedSyncRequestRecord.fromJson(active.request.toJson().put("revision", 2).put("status", "stopping"))
        f.gateway.rows = listOf(active); f.gateway.first = listOf(stopping)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(listOf(active), f.model.state.value.folders)
        assertEquals(stopping, f.model.state.value.observedRequest(active))
        assertTrue(f.model.act(active, ManagedFolderAction.Sync)); f.queue.drain()
        assertEquals(0, f.gateway.actions)
        assertTrue(f.model.state.value.error!!.contains("waiting for cleanup"))
        f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(stopping, f.model.state.value.observedRequest(active))
        assertEquals(listOf(active), f.gateway.rows)
        f.gateway.actual = BINDING.copy(nonce = "2".repeat(32))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.observedFolderRequests.isEmpty())
        assertEquals(active.request, f.model.state.value.observedRequest(active))
    }

    @Test fun folderStatusProjectionRejectsUnrelatedIdentityAndOlderRecords() = fixture { f ->
        val active = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 2)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        fun stopped() = active.request.toJson().put("revision", 3).put("status", "stopping")
        val wrongAccount = stopped().apply { getJSONObject("intent").put("expected_account", "9".repeat(64)) }
        val wrongOperation = stopped().apply { getJSONObject("operation_id").put("sequence", 2) }
        val changedIntent = stopped().apply { getJSONObject("intent").put("suggested_name", "Another folder") }
        for (json in listOf(wrongAccount, wrongOperation, changedIntent,
            stopped().put("attachment_id", "9".repeat(32)), stopped().put("selected_mode", "send_only"),
            stopped().put("revision", 1), stopped().put("revision", 2))) {
            f.gateway.rows = listOf(active); f.gateway.first = listOf(ManagedSyncRequestRecord.fromJson(json))
            assertTrue(f.model.refresh()); f.queue.drain()
            assertEquals(active.request, f.model.state.value.observedRequest(active))
            assertEquals(listOf(active), f.model.state.value.folders)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w320dp-h480dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun progressUpdateKeepsUserScrollAwayFromRetainedFocus() = fixture { f ->
        val folder = activeRow()
        f.gateway.rows = listOf(folder)
        f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        val cycle = ManagedCycleActivity(BINDING, ID, progress = ManagedFolderRunProgress(123, 456))
        f.gateway.activities.value = cycle
        val controller = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
        val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
        val delay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
        val previousScale = RuntimeEnvironment.getFontScale()
        val previousTouch = org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        var ui: CenteralNativeUi? = null
        var workspace: NativeManagedFoldersWorkspace? = null
        try {
            org.robolectric.shadows.ShadowChoreographer.setPaused(true)
            org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
            RuntimeEnvironment.setFontScale(1f)
            val activity = controller.create().get()
            val native = CenteralNativeUi(activity, dark = false)
            ui = native
            val route = NativeManagedFoldersWorkspace(native, f.model)
            workspace = route
            activity.setContentView(route.view)
            native.bindWindow(route.view)
            activity.window.setLayout(320, 480)
            route.bind(OWNER)
            val visibilityKey = "robolectric.areWindowsMarkedVisible"
            val previousVisibility = System.setProperty(visibilityKey, "true")
            try {
                controller.start().postCreate(null).resume().visible().topActivityResumed(true)
            } finally {
                if (previousVisibility == null) System.clearProperty(visibilityKey)
                else System.setProperty(visibilityKey, previousVisibility)
            }
            val decor = activity.window.decorView
            val viewport = route.view.viewport
            fun nodes() = route.view.visibleDescendants().toList()
            fun progress(count: Int) = nodes().filterIsInstance<ParagraphView>().singleOrNull {
                it.getText() == "Syncing · $count of 456 file actions"
            }
            fun control(tag: String) = nodes().single { it.tag == tag }
            fun fullyVisible(view: View): Boolean {
                val bounds = android.graphics.Rect()
                return view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
            }
            fun frame(label: String, ready: () -> Boolean) {
                val end = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(10)
                do {
                    f.queue.drain()
                    org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper())
                        .idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
                    decor.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, 320, 480)
                    if (ready()) return
                    Thread.sleep(2)
                } while (System.nanoTime() < end)
                fail("Managed folder did not reach $label; scroll=${viewport.scrollY}, focus=${decor.findFocus()?.tag}, " +
                    "windowFocus=${route.view.hasWindowFocus()}, touchMode=${route.view.isInTouchMode}")
            }
            frame("attached counted progress") { route.view.isAttachedToWindow && progress(123) != null }
            controller.windowFocusChanged(true)
            instrumentation.setInTouchMode(false)
            frame("window focus") { route.view.hasWindowFocus() }
            val details = control("$ID/details")
            assertTrue(details.requestFocusFromTouch())
            frame("visible focused Details") { !route.view.isInTouchMode && details.isFocused && fullyVisible(details) }
            val focusedScroll = viewport.scrollY
            assertTrue("The fixture must overflow", focusedScroll > 0)
            val pointer = android.view.MotionEvent.PointerProperties().apply {
                id = 0
                toolType = android.view.MotionEvent.TOOL_TYPE_MOUSE
            }
            fun scrollUp(axisValue: Float) {
                val point = android.view.MotionEvent.PointerCoords().apply {
                    x = viewport.width / 2f
                    y = viewport.height / 2f
                    setAxisValue(android.view.MotionEvent.AXIS_VSCROLL, axisValue)
                }
                val now = android.os.SystemClock.uptimeMillis()
                val wheel = android.view.MotionEvent.obtain(now, now, android.view.MotionEvent.ACTION_SCROLL,
                    1, arrayOf(pointer), arrayOf(point), 0, 0, 1f, 1f, 0, 0, android.view.InputDevice.SOURCE_MOUSE, 0)
                try {
                    assertTrue("The real viewport consumes wheel $axisValue", viewport.dispatchGenericMotionEvent(wheel))
                } finally { wheel.recycle() }
            }
            val contentHeight = viewport.getChildAt(0).height
            val progressHeight = requireNotNull(progress(123)).height
            fun assertProgressPreservesScroll(count: Int) {
                val chosenScroll = viewport.scrollY
                assertFalse(route.view.isInTouchMode)
                f.gateway.activities.value = ManagedCycleActivity(BINDING, ID,
                    progress = ManagedFolderRunProgress(count, 456), cycle = cycle.cycle)
                frame("count $count laid out") { progress(count)?.height == progressHeight && !decor.isLayoutRequested }
                assertEquals("Progress does not change content height", contentHeight, viewport.getChildAt(0).height)
                assertSame(details, control("$ID/details"))
                assertTrue(details.isFocused)
                assertEquals("Passive progress at $count must preserve the user's scroll", chosenScroll, viewport.scrollY)
            }

            scrollUp(0.25f)
            frame("focused Details partly clipped after fractional wheel") {
                val visible = android.graphics.Rect()
                viewport.scrollY < focusedScroll && details.isFocused && details.getGlobalVisibleRect(visible) &&
                    visible.width() == details.width && visible.height() in 1 until details.height
            }
            val partialScroll = viewport.scrollY
            assertProgressPreservesScroll(124)

            scrollUp(20f)
            frame("focused Details fully offscreen after wheel") {
                viewport.scrollY < partialScroll && details.isFocused && !details.getGlobalVisibleRect(android.graphics.Rect())
            }
            val chosenScroll = viewport.scrollY
            assertProgressPreservesScroll(125)

            // Enter is an explicit disclosure even when the retained focus was scrolled offscreen.
            try {
                assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)))
            } finally {
                assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER)))
            }
            frame("explicit disclosure revealed") {
                androidx.core.view.accessibility.AccessibilityNodeInfoCompat.wrap(details.createAccessibilityNodeInfo())
                    .stateDescription?.toString() == "Expanded" && fullyVisible(details)
            }
            assertSame(details, control("$ID/details"))
            assertTrue(details.isFocused)
            assertTrue(viewport.scrollY > chosenScroll)

            // Ordinary actions are replaced on a snapshot; their fresh focus still transfers and reveals.
            val refresh = control("/Refresh")
            assertTrue(refresh.requestFocus())
            frame("Refresh focused") { refresh.isFocused && fullyVisible(refresh) }
            f.gateway.activities.value = ManagedCycleActivity(BINDING, ID,
                progress = ManagedFolderRunProgress(126, 456), cycle = cycle.cycle)
            frame("replacement Refresh focused") { progress(126) != null &&
                control("/Refresh") !== refresh && control("/Refresh").isFocused && fullyVisible(control("/Refresh")) }
            assertEquals(0, f.gateway.actions)
            assertEquals(0, f.gateway.approvals)
            assertEquals(0, f.gateway.starts)
            assertEquals(listOf(folder), f.model.state.value.folders)
        } finally {
            try {
                workspace?.close()
                ui?.close()
                controller.pause().stop().destroy()
            } finally {
                RuntimeEnvironment.setFontScale(previousScale)
                instrumentation.setInTouchMode(previousTouch)
                org.robolectric.shadows.ShadowChoreographer.setFrameDelay(delay)
                org.robolectric.shadows.ShadowChoreographer.setPaused(paused)
            }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h1200dp-port-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun localDetailsSurviveTimestampUpdateAcrossRecreation() =
        exerciseLocalDetailsRecreation(replaceAttachment = false)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h1200dp-port-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun localDetailsDoNotTransferToReplacementAttachment() =
        exerciseLocalDetailsRecreation(replaceAttachment = true)

    @Test
    @Config(sdk = [35], qualifiers = "w900dp-h1200dp-port-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun legacyLocalDetailsRestoreHonorsExplicitEmptyNewState() {
        for (emptyOverride in listOf(false, true))
            exerciseLocalDetailsRecreation(replaceAttachment = false, legacyEmptyOverride = emptyOverride)
    }

    private fun exerciseLocalDetailsRecreation(replaceAttachment: Boolean, legacyEmptyOverride: Boolean? = null) = fixture { f ->
        val completedAt = 1_700_000_000_000L
        val original = activeRow().let { if (legacyEmptyOverride == null) it else it.copy(lastCompletedSyncMs = completedAt) }
        val appFilter = original.request.appId
        f.gateway.rows = listOf(original)
        f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
        val delay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
        val scale = RuntimeEnvironment.getFontScale()
        var controller: org.robolectric.android.controller.ActivityController<androidx.activity.ComponentActivity>? = null
        var native: CenteralNativeUi? = null
        var workspace: NativeManagedFoldersWorkspace? = null
        fun closeHost() {
            val oldController = controller.also { controller = null }
            val oldNative = native.also { native = null }
            val oldWorkspace = workspace.also { workspace = null }
            try { oldWorkspace?.close() } finally {
                try { oldNative?.close() } finally { oldController?.pause()?.stop()?.destroy() }
            }
        }
        fun mount(saved: android.os.Bundle? = null) {
            val host = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
            controller = host
            val activity = host.create().get()
            val ui = CenteralNativeUi(activity, dark = false).also { native = it }
            val route = NativeManagedFoldersWorkspace(ui, f.model, saved).also { workspace = it }
            activity.setContentView(route.view)
            ui.bindWindow(route.view)
            activity.window.setLayout(900, 1200)
            route.bind(OWNER, appFilter)
            val key = "robolectric.areWindowsMarkedVisible"
            val previous = System.setProperty(key, "true")
            try { host.start().postCreate(null).resume().visible().topActivityResumed(true) } finally {
                if (previous == null) System.clearProperty(key) else System.setProperty(key, previous)
            }
        }
        fun nodes() = checkNotNull(workspace).view.visibleDescendants().toList()
        fun details(id: String) = nodes().filterIsInstance<smallthingz.ui.components.NativeMaterialButtonView>()
            .single { it.tag == "$id/details" }
        fun fullyVisible(view: View): Boolean {
            val bounds = android.graphics.Rect()
            return view.isAttachedToWindow && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
        }
        fun frame(label: String, ready: () -> Boolean) {
            val decor = checkNotNull(controller).get().window.decorView
            val end = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(10)
            do {
                f.queue.drain()
                org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper())
                    .idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
                decor.measure(View.MeasureSpec.makeMeasureSpec(900, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(1200, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 900, 1200)
                if (decor.isAttachedToWindow && !decor.isLayoutRequested && ready()) {
                    val bitmap = android.graphics.Bitmap.createBitmap(900, 1200, android.graphics.Bitmap.Config.ARGB_8888)
                    try { decor.draw(android.graphics.Canvas(bitmap)) } finally { bitmap.recycle() }
                    return
                }
                Thread.sleep(2)
            } while (System.nanoTime() < end)
            fail("Managed local Details did not reach $label")
        }
        fun assertDisclosure(id: String, expanded: Boolean) {
            val button = details(id)
            assertTrue(fullyVisible(button))
            assertEquals(if (expanded) "Hide details" else "Details and removal", button.label.getText())
            val node = requireNotNull(button.createAccessibilityNodeInfo())
            try {
                assertTrue(node.isVisibleToUser && node.isEnabled && node.isClickable)
                assertEquals(if (expanded) "Expanded" else "Collapsed",
                    androidx.core.view.accessibility.AccessibilityNodeInfoCompat.wrap(node).stateDescription?.toString())
            } finally { node.recycle() }
            assertEquals(expanded, nodes().filterIsInstance<ParagraphView>().any {
                it.getText().endsWith("\nConfiguration: $id")
            })
        }
        try {
            org.robolectric.shadows.ShadowChoreographer.setPaused(true)
            org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
            RuntimeEnvironment.setFontScale(1f)
            mount()
            frame("initial Details") { nodes().any { it.tag == "$ID/details" && fullyVisible(it) } }
            assertDisclosure(ID, expanded = false)
            assertTrue(details(ID).performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            frame("expanded original folder") { fullyVisible(details(ID)) }
            assertDisclosure(ID, expanded = true)
            val savedOwner = f.model.state.value.owner
            val savedBinding = f.model.state.value.binding
            assertEquals(OWNER, savedOwner)
            assertEquals(BINDING, savedBinding)
            assertEquals(listOf(original), f.model.state.value.folders)
            val oldActivity = checkNotNull(controller).get()
            val oldView = checkNotNull(workspace).view
            val saved = checkNotNull(workspace).save()
            closeHost()
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper())
                .idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
            assertTrue(oldActivity.isDestroyed)
            assertFalse(oldView.isAttachedToWindow)

            val updated = original.copy(lastCompletedSyncMs = completedAt)
            val replacementId = "e".repeat(32)
            val displayed = if (replaceAttachment) updated.copy(attachmentId = replacementId,
                request = ManagedSyncRequestRecord.fromJson(updated.request.toJson().put("attachment_id", replacementId))) else updated
            if (!replaceAttachment) assertEquals(original,
                displayed.copy(lastCompletedSyncMs = original.lastCompletedSyncMs))
            assertEquals(appFilter, displayed.request.appId)
            f.gateway.rows = listOf(displayed)
            assertTrue(f.model.refresh()); f.queue.drain()
            assertEquals(savedOwner, f.model.state.value.owner)
            assertEquals(savedBinding, f.model.state.value.binding)
            assertEquals(checkNotNull(savedBinding).nonce, checkNotNull(f.model.state.value.binding).nonce)
            assertEquals(listOf(displayed), f.model.state.value.folders)
            assertFalse(f.model.state.value.busy)
            legacyEmptyOverride?.let { emptyOverride ->
                assertEquals("Legacy restoration must use an unchanged record", original, displayed)
                val draft = checkNotNull(saved.getBundle("draft"))
                val identity = android.util.Base64.encodeToString(java.security.MessageDigest.getInstance("SHA-256")
                    .digest(original.toJson().toString().toByteArray(Charsets.UTF_8)), android.util.Base64.NO_WRAP)
                draft.remove("expandedAttachments")
                draft.putStringArrayList("expanded", arrayListOf(identity))
                if (emptyOverride) draft.putStringArrayList("expandedAttachments", arrayListOf<String>())
            }
            // Primary regressions replay the untouched production Bundle; only legacy cases translate expansion fields.
            mount(saved)
            assertNotSame(oldActivity, checkNotNull(controller).get())
            val timestamp = "Last synced ${java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                java.text.DateFormat.SHORT).format(java.util.Date(completedAt))}"
            frame("replacement host with the latest timestamp") {
                nodes().any { it.tag == "${displayed.attachmentId}/details" && fullyVisible(it) } &&
                    nodes().filterIsInstance<ParagraphView>().any { it.getText() == timestamp && fullyVisible(it) }
            }
            assertTrue(nodes().filterIsInstance<ParagraphView>().any { it.getText() == timestamp && fullyVisible(it) })
            assertEquals(listOf(displayed), f.model.state.value.folders)
            assertEquals(0, f.gateway.actions)
            assertEquals(0, f.gateway.approvals)
            assertEquals(0, f.gateway.starts)
            assertDisclosure(displayed.attachmentId, expanded = !replaceAttachment && legacyEmptyOverride != true)
        } finally {
            try { closeHost() } finally {
                RuntimeEnvironment.setFontScale(scale)
                org.robolectric.shadows.ShadowChoreographer.setFrameDelay(delay)
                org.robolectric.shadows.ShadowChoreographer.setPaused(paused)
            }
        }
    }

    @Test
    @Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w900dp-h800dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun folderWorkspaceKeepsActionsReachableAndRemovalBehindFocusedDetails() {
        for ((width, height) in listOf(320 to 640, 480 to 800, 900 to 412)) fixture { f ->
            val longName = "Shared browser extension preferences and carefully preserved local documents"
            val longApp = "Browser extension settings and personal workspace integration"
            val active = row().copy(localName = longName, phase = ManagedLocalPhase.Active,
                request = ManagedSyncRequestRecord.fromJson(request().toJson()
                    .put("status", ManagedSyncStatus.Approved.wire).put("attachment_id", ID)
                    .put("selected_mode", ManagedSyncMode.ReceiveOnly.wire)))
            f.gateway.rows = listOf(active)
            f.gateway.first = emptyList()
            assertTrue(f.model.refresh()); f.queue.drain()
            fun newController() = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
            var mountedController: AutoCloseable? = null
            lateinit var activity: androidx.activity.ComponentActivity
            val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
            val delay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
            var host: View? = null
            var ui: CenteralNativeUi? = null
            var workspace: NativeManagedFoldersWorkspace? = null
            var feedbackBitmap: android.graphics.Bitmap? = null
            var feedbackCanvas: android.graphics.Canvas? = null
            var primaryFailure: Throwable? = null
            val originalFontScale = RuntimeEnvironment.getFontScale()
            var stoppedFontScale: Float? = null
            val instrumentation = InstrumentationRegistry.getInstrumentation()
            val previousTouch = org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()
            fun views() = (listOf(activity.window.decorView) +
                android.view.inspector.WindowInspector.getGlobalWindowViews() +
                org.robolectric.shadows.ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView })
                .distinct().filter { it.isAttachedToWindow && it.visibility == View.VISIBLE }
            fun nodes(): List<View> = views().flatMap { it.visibleDescendants().toList() }
            fun hasText(node: View, label: String) = node is ParagraphView && node.getText().let {
                it == label || (label.startsWith("Account: ") && it.endsWith("\n$label"))
            }
            fun action(label: String): View = nodes().single { node ->
                if (node !is smallthingz.ui.components.NativeMaterialButtonView) return@single false
                val info = node.createAccessibilityNodeInfo() ?: return@single false
                val children = arrayListOf<View>()
                node.addChildrenForAccessibility(children)
                info.isClickable && (info.contentDescription?.toString() == label || children.any { hasText(it, label) })
            }
            fun click(label: String) {
                assertTrue(action(label).performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_CLICK, null))
            }
            fun renderedLabelFailures(
                layout: Paragraph,
                textSize: IntSize,
                position: Offset,
                clippedNode: Rect,
                viewport: Rect,
                label: String,
            ): List<String> {
                // MultiParagraph can retain the available width while Text measures to
                // its content. Check rendered lines, not that unused paragraph width.
                val lineFailures = mutableListOf<String>()
                if (!listOf(position.x, position.y, clippedNode.left, clippedNode.top, clippedNode.right, clippedNode.bottom,
                        viewport.left, viewport.top, viewport.right, viewport.bottom).all { it.isFinite() } ||
                    clippedNode.width <= 0f || clippedNode.height <= 0f || viewport.width <= 0f || viewport.height <= 0f) {
                    lineFailures += "The actual text or viewport geometry is invalid"
                }
                if (layout.height > textSize.height || layout.didExceedMaxLines || layout.lineCount == 0 ||
                    textSize.width <= 0 || textSize.height <= 0) {
                    lineFailures += "Text height/line count does not fit"
                }
                var coveredCharacters = 0
                for (line in 0 until layout.lineCount) {
                    if (layout.getLineStart(line) != coveredCharacters || layout.isLineEllipsized(line)) {
                        lineFailures += "Line $line omits characters or is ellipsized"
                    }
                    coveredCharacters = layout.getLineEnd(line)
                    val left = layout.getLineLeft(line)
                    val right = layout.getLineRight(line)
                    val top = layout.getLineTop(line)
                    val bottom = layout.getLineBottom(line)
                    if (!left.isFinite() || !right.isFinite() || !top.isFinite() || !bottom.isFinite() ||
                        left < 0f || right > textSize.width || top < 0f || bottom > textSize.height ||
                        position.x + left < clippedNode.left || position.x + right > clippedNode.right ||
                        position.y + top < clippedNode.top || position.y + bottom > clippedNode.bottom ||
                        position.x + left < viewport.left || position.x + right > viewport.right ||
                        position.y + top < viewport.top || position.y + bottom > viewport.bottom) {
                        lineFailures += "Rendered line $line exceeds the actual text node or visible viewport"
                    }
                }
                if (coveredCharacters != label.length || (layout.lineCount > 0 &&
                        layout.getLineEnd(layout.lineCount - 1, visibleEnd = true) != label.length)) {
                    lineFailures += "The complete label suffix is not rendered"
                }
                return lineFailures
            }
            fun frame(label: String, ready: () -> Boolean) {
                val started = System.nanoTime()
                val deadline = started + java.util.concurrent.TimeUnit.SECONDS.toNanos(10)
                var frames = 0
                var queueNanos = 0L
                var looperNanos = 0L
                var layoutNanos = 0L
                var predicateNanos = 0L
                try {
                    do {
                        frames++
                        var stageStarted = System.nanoTime()
                        f.queue.drain()
                        queueNanos += System.nanoTime() - stageStarted
                        stageStarted = System.nanoTime()
                        org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
                        looperNanos += System.nanoTime() - stageStarted
                        stageStarted = System.nanoTime()
                        views().forEach { view ->
                            view.measure(android.view.View.MeasureSpec.makeMeasureSpec(width, android.view.View.MeasureSpec.EXACTLY),
                                android.view.View.MeasureSpec.makeMeasureSpec(height, android.view.View.MeasureSpec.EXACTLY))
                            view.layout(0, 0, width, height)
                        }
                        layoutNanos += System.nanoTime() - stageStarted
                        stageStarted = System.nanoTime()
                        val reached = ready()
                        predicateNanos += System.nanoTime() - stageStarted
                        if (reached) return
                        Thread.sleep(2)
                    } while (System.nanoTime() < deadline)
                    fail("Managed folder workspace did not reach $label at ${width}x$height")
                } catch (failure: Throwable) {
                    try {
                        val current = f.model.state.value
                        val decor = activity.window.decorView
                        val semantics = nodes()
                        val knownLabels = listOf("No pending requests.", "Managed for your apps", "Requests", "Saved folders",
                            "Updating app folders...", "Finishing the current folder operation...", "Enabled", "Syncing...",
                            "Requests are unavailable until the account is ready.", "Updating requests...",
                            "Requests could not be checked. Refresh to try again.", "Refresh to load requests.", "No pending requests found so far.")
                        println("Managed frame failure: stage=$label viewport=${width}x$height frames=$frames " +
                            "elapsedMs=${(System.nanoTime() - started) / 1_000_000} queueMs=${queueNanos / 1_000_000} " +
                            "looperMs=${looperNanos / 1_000_000} layoutMs=${layoutNanos / 1_000_000} predicateMs=${predicateNanos / 1_000_000} " +
                            "modelOwnerMatches=${current.owner == OWNER} bindingMatches=${current.binding == BINDING} " +
                            "busy=${current.busy} picker=${current.picker != null} requests=${current.requests.size} folders=${current.folders.size} " +
                            "errorPresent=${current.error != null} noticePresent=${current.notice != null} queuePending=${f.queue.pendingCount} " +
                            "expectedEmptyLabel=${managedRequestsEmptyMessage(OWNER, current)} " +
                            "fixtureActions=${f.gateway.actions} approvals=${f.gateway.approvals} starts=${f.gateway.starts} " +
                            "attached=${host?.isAttachedToWindow} host=${host?.width}x${host?.height} " +
                            "viewFocus=${host?.hasFocus()} windowFocus=${decor.hasWindowFocus()} " +
                            "lifecycle=${activity.lifecycle.currentState} activeAttachment=${current.activeAttachmentId} " +
                            "choreographerPaused=${org.robolectric.shadows.ShadowChoreographer.isPaused()} " +
                            "nodeCount=${semantics.size} knownLabels=${knownLabels.filter { text -> semantics.any { hasText(it, text) } }} " +
                            "nodeGeometry=${semantics.take(16).map { node -> listOf(node.id, node.positionInRoot, node.size, node.boundsInRoot) }} " +
                            "exception=${failure.javaClass.name}")
                        System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { captureDirectory ->
                            val view = requireNotNull(host)
                            check(view.width in 1..900 && view.height in 1..800)
                            val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                            try {
                                view.draw(android.graphics.Canvas(image))
                                val directory = java.io.File(captureDirectory).toPath()
                                check(java.nio.file.Files.isDirectory(directory))
                                val output = directory.resolve("managed-frame-failure-${width}x$height.png")
                                java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                    java.nio.file.StandardOpenOption.WRITE).use {
                                    check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                                }
                            } finally { image.recycle() }
                        }
                    } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                    throw failure
                }
            }
            fun closeWorkspace() {
                host = null
                val route = workspace
                workspace = null
                route?.close()
            }
            fun closeUi() {
                val native = ui
                ui = null
                native?.close()
            }
            fun closeController() {
                val current = mountedController
                mountedController = null
                current?.close()
            }
            fun mount(scale: Float = originalFontScale) {
                val saved = workspace?.save()
                val report = f.model.state.value.peerReview
                closeWorkspace()
                closeUi()
                closeController()
                if (RuntimeEnvironment.getFontScale() != scale) RuntimeEnvironment.setFontScale(scale)
                val controller = newController()
                mountedController = controller
                activity = controller.create().get()
                val native = CenteralNativeUi(activity, width == 900)
                ui = native
                val route = NativeManagedFoldersWorkspace(native, f.model, saved)
                workspace = route
                host = route.view
                activity.setContentView(route.view)
                native.bindWindow(route.view)
                // Platform traversals and the fixture's measure/layout pass must size the
                // Activity alike, especially for the 412px-high case on the 800dp test display.
                activity.window.setLayout(width, height)
                route.bind(OWNER, appName = { longApp })
                controller.start().postCreate(null).resume().visible().topActivityResumed(true)
                assertEquals(androidx.lifecycle.Lifecycle.State.RESUMED, activity.lifecycle.currentState)
                assertEquals(scale, activity.resources.configuration.fontScale, 0f)
                val decor = activity.window.decorView
                frame("workspace attached to the activity window") {
                    decor.isAttachedToWindow && route.view.isAttachedToWindow && route.view.rootView === decor
                }
                controller.windowFocusChanged(true)
                frame("workspace received window focus") { route.view.hasWindowFocus() }
                if (report != null) {
                    assertTrue(f.model.showPeerReports(report.row))
                    f.queue.drain()
                    if (report.details) f.model.peerDetails(true)
                    report.selected?.let { assertTrue(f.model.selectPeer(it)) }
                }
            }
            fun fontScale(value: Float?) {
                stoppedFontScale = value
                val next = value ?: originalFontScale
                if (RuntimeEnvironment.getFontScale() != next) {
                    mount(next)
                }
            }
            fun scroll() = checkNotNull(workspace).view.viewport
            fun visible(label: String): Boolean {
                val text = nodes().firstOrNull { hasText(it, label) } ?: return false
                val node = text.buttonOrSelf()
                val viewport = scroll().boundsInRoot
                val bounds = node.boundsInRoot
                return node.width > 0 && node.height > 0 && bounds.width == node.width.toFloat() &&
                    bounds.height == node.height.toFloat() && bounds.top >= viewport.top && bounds.bottom <= viewport.bottom
            }
            fun reveal(label: String) {
                frame("mounted $label") { nodes().any { hasText(it, label) } }
                val node = nodes().first { hasText(it, label) }.buttonOrSelf()
                node.requestRectangleOnScreen(android.graphics.Rect(0, 0, node.width, node.height), true)
                frame("fully reachable $label") { visible(label) }
            }
            fun captureWorkspace(filename: String) {
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { path ->
                    val view = requireNotNull(host)
                    val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        view.draw(android.graphics.Canvas(image))
                        val output = java.io.File(path).toPath().resolve(filename)
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { image.recycle() }
                }
            }
            try {
                org.robolectric.shadows.ShadowChoreographer.setPaused(true)
                org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
                mount()
                val renderedScheme = checkNotNull(ui).environment.palette
                frame("settled real model") { nodes().any { hasText(it, "No pending requests.") } }
                if (width == 320) {
                    val progressLabel = "Syncing · 123 of 456 file actions"
                    fontScale(2f)
                    val cycle = ManagedCycleActivity(BINDING, ID)
                    f.gateway.activities.value = cycle
                    frame("active cycle without a counted plan") { f.model.state.value.activeAttachmentId == ID }
                    reveal("Syncing...")
                    assertFalse(nodes().any { hasText(it, progressLabel) })
                    f.gateway.activities.value = ManagedCycleActivity(BINDING, ID,
                        progress = ManagedFolderRunProgress(123, 456), cycle = cycle.cycle)
                    frame("active local file counts") { nodes().any { hasText(it, progressLabel) } }
                    reveal(progressLabel)
                    val text = nodes().single { hasText(it, progressLabel) }
                    val layout = text.renderedParagraph()
                    assertEquals(2f, layout.paragraphIntrinsics.density.fontScale, 0f)
                    assertTrue(layout.lineCount > 1)
                    assertTrue(renderedLabelFailures(layout, text.size, text.positionInRoot, text.boundsInRoot,
                        scroll().boundsInRoot, progressLabel).isEmpty())
                    frame("stable managed progress before capture") { visible(progressLabel) }
                    captureWorkspace("managed-folder-live-progress-font2-${width}x$height.png")
                    f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, cycle = cycle.cycle)
                    frame("file counts withdrawn while cleanup remains active") {
                        nodes().any { hasText(it, "Syncing...") } && nodes().none { hasText(it, progressLabel) }
                    }
                    f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false, cycle = cycle.cycle)
                    frame("awaited closure") { f.model.state.value.activeAttachmentId == null && nodes().none { hasText(it, "Syncing...") } }
                    assertEquals(listOf(active), f.model.state.value.folders)
                    assertNull(f.model.state.value.folders.single().lastCompletedSyncMs)

                    val emptyCopies = "No preserved copies recorded for this folder."
                    val missingHistory = "Existing engine history is unavailable for this attachment. Sync may not have run yet; no storage was created to inspect it."
                    val locationNotice = "Recorded locations for review. No files are opened, overwritten or removed here. Copies may have moved or changed since these records were saved."
                    val oneCopy = "Preserved copy records: 1. These include retained replacement or recovery backups, not only conflicts."
                    val recoveryNotice = "Local replacement recovery is still pending. Reviewing these records does not complete recovery."
                    val conflictCount = "Latest recorded conflict count: 1"
                    val date = "Recorded ${java.text.DateFormat.getDateTimeInstance().format(java.util.Date(1000L))}"
                    fun checkCopyReview(message: String, existingStore: Boolean, records: List<ManagedPreservedCopy>) {
                        f.gateway.copySnapshot = { binding -> ManagedPreservedCopies(binding, existingStore,
                            if (existingStore) 1 else null, if (existingStore) 1000L else null,
                            existingStore, records) }
                        reveal("Review preserved copies")
                        click("Review preserved copies"); f.queue.drain()
                        frame("exact copy history message") { nodes().any { hasText(it, message) } }
                        reveal(message)
                        val label = nodes().single { hasText(it, message) }
                        val copyLayout = label.renderedParagraph()
                        assertEquals(2f, copyLayout.paragraphIntrinsics.density.fontScale, 0f)
                        assertTrue(renderedLabelFailures(copyLayout, label.size, label.positionInRoot, label.boundsInRoot,
                            scroll().boundsInRoot, message).isEmpty())
                        assertEquals(records.isNotEmpty(), nodes().any { hasText(it, locationNotice) })
                        assertEquals(records.isNotEmpty(), nodes().any { hasText(it, oneCopy) })
                        assertEquals(records.isNotEmpty(), nodes().any { hasText(it, "Original location: document.txt\nSaved name: saved-copy.txt") })
                        assertEquals(existingStore, nodes().any { hasText(it, conflictCount) })
                        assertEquals(existingStore, nodes().any { hasText(it, date) })
                        assertEquals(existingStore, nodes().any { hasText(it, recoveryNotice) })
                        assertEquals(message == emptyCopies, nodes().any { hasText(it, emptyCopies) })
                        assertEquals(message == missingHistory, nodes().any { hasText(it, missingHistory) })
                        if (message == emptyCopies) captureWorkspace("managed-folder-preserved-copies-empty-font2-${width}x$height.png")
                        if (records.isNotEmpty()) reveal(locationNotice)
                        reveal("Hide copies")
                        click("Hide copies")
                        frame("copy review closed") { nodes().none { hasText(it, "Preserved local copies") } }
                    }
                    checkCopyReview(emptyCopies, true, emptyList())
                    checkCopyReview(oneCopy, true, listOf(ManagedPreservedCopy("document.txt", "saved-copy.txt", false, "replace")))
                    checkCopyReview(missingHistory, false, emptyList())
                    assertEquals(0, f.gateway.actions)
                    assertEquals(0, f.gateway.approvals)
                    assertEquals(listOf(active), f.model.state.value.folders)
                    return@fixture
                }
                assertFalse(nodes().any { hasText(it, "Requests") })
                assertTrue(nodes().any { hasText(it, "Enabled") })
                assertFalse(nodes().any { hasText(it, "Stopping needs attention") })
                assertFalse(nodes().any { hasText(it, "Remove...") })
                f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
                frame("observed current cycle") { nodes().any { hasText(it, "Syncing...") } }
                f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
                frame("cycle observation ended without a success claim") {
                    f.model.state.value.activeAttachmentId == null && nodes().none { hasText(it, "Syncing...") }
                }
                assertEquals(listOf(active), f.model.state.value.folders)
                assertFalse(nodes().any { it is ParagraphView && it.getText().startsWith("Last synced ") })
                for (label in listOf(longName, longApp)) {
                    reveal(label)
                    val node = nodes().single { hasText(it, label) }
                    val layout = node.renderedParagraph()
                    val lineFailures = renderedLabelFailures(layout, node.size, node.positionInRoot, node.boundsInRoot, scroll().boundsInRoot, label)
                    var evidenceFailure: Throwable? = null
                    var diagnostic = ""
                    if (lineFailures.isNotEmpty()) {
                        try {
                            diagnostic = buildString {
                                append("label=$label; renderedFailures=$lineFailures; requestedViewport=${width}x$height; ")
                                append("host=${checkNotNull(host).width}x${checkNotNull(host).height}; density=${activity.resources.displayMetrics.density}; ")
                                append("fontScale=${layout.paragraphIntrinsics.density.fontScale}; constraints=${layout.constraints}; ")
                                append("nodeSize=${node.size}; position=${node.positionInRoot}; clippedBounds=${node.boundsInRoot}; ")
                                append("scrollViewport=${scroll().boundsInRoot}; paragraph=${layout.width}x${layout.height}; ")
                                append("maxLines=${layout.maxLines}; exceeded=${layout.didExceedMaxLines}; lineCount=${layout.lineCount}; ")
                                for (line in 0 until minOf(layout.lineCount, 16)) {
                                    append("line$line[start=${layout.getLineStart(line)}, end=${layout.getLineEnd(line)}, ")
                                    append("visibleEnd=${layout.getLineEnd(line, visibleEnd = true)}, ellipsized=${layout.isLineEllipsized(line)}, ")
                                    append("left=${layout.getLineLeft(line)}, right=${layout.getLineRight(line)}, ")
                                    append("top=${layout.getLineTop(line)}, bottom=${layout.getLineBottom(line)}]; ")
                                }
                            }
                            println("Managed folder label overflow: $diagnostic")
                            val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                            if (captureDirectory.isNullOrBlank()) {
                                println("Owned overflow PNG not requested: CENTERAL_TEST_CAPTURE_DIR is unset")
                            } else {
                                val view = requireNotNull(host)
                                check(view.width in 1..900 && view.height in 1..800)
                                val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                                try {
                                    view.draw(android.graphics.Canvas(image))
                                    val directory = java.io.File(captureDirectory).toPath()
                                    check(java.nio.file.Files.isDirectory(directory))
                                    val kind = if (label == longName) "folder" else "app"
                                    val output = directory.resolve("managed-label-overflow-${width}x$height-$kind.png")
                                    java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                        java.nio.file.StandardOpenOption.WRITE).use {
                                        check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                                    }
                                    println("Owned overflow PNG: $output (${view.width}x${view.height})")
                                } finally { image.recycle() }
                            }
                        } catch (failure: Throwable) { evidenceFailure = failure }
                    }
                    try { assertTrue("Full folder/app label wraps without truncation: $diagnostic", lineFailures.isEmpty()) }
                    catch (failure: Throwable) { evidenceFailure?.let(failure::addSuppressed); throw failure }
                    if (width == 480 && label == longName) {
                        // Exercise the oracle against a genuinely truncated paragraph,
                        // then a real line placed one pixel outside the visible viewport.
                        val truncated = Paragraph(layout.paragraphIntrinsics, smallthingz.ui.unit.Constraints(maxWidth = 80),
                            maxLines = 1, overflow = smallthingz.ui.text.style.TextOverflow.Ellipsis)
                        assertTrue("An ellipsized rendered label must be rejected",
                            renderedLabelFailures(truncated, IntSize(80, kotlin.math.ceil(truncated.height).toInt()), node.positionInRoot, node.boundsInRoot, scroll().boundsInRoot, label).isNotEmpty())
                        val viewport = scroll().boundsInRoot
                        val clipped = viewport.copy(right = node.positionInRoot.x + layout.getLineRight(0) - 1f)
                        assertTrue("A rendered line outside the visible viewport must be rejected",
                            renderedLabelFailures(layout, node.size, node.positionInRoot, node.boundsInRoot, clipped, label).isNotEmpty())
                        assertTrue("A rendered line clipped by its own node must be rejected",
                            renderedLabelFailures(layout, node.size, node.positionInRoot,
                                node.boundsInRoot.copy(right = clipped.right), viewport, label).isNotEmpty())
                    }
                }
                // Extend this actual workspace fixture only for the new disclosure. These
                // captures do not substitute for native Main theme/device qualification.
                fun capturePeer(kind: String) {
                    repeat(3) { frame("stable device report $kind") { !f.model.state.value.peerReview!!.loading } }
                    captureWorkspace("managed-device-report-$kind-${width}x$height.png")
                }
                instrumentation.setInTouchMode(false)
                fun peerEnter() {
                    var failure: Throwable? = null
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (caught: Throwable) { failure = caught; throw caught }
                    finally {
                        try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                        catch (up: Throwable) { failure?.addSuppressed(up) ?: throw up }
                    }
                }
                reveal("Device reports")
                val peerDisclosure = action("Device reports")
                assertTrue("Device reports enters keyboard mode on its attached window",
                    peerDisclosure.requestFocusFromTouch())
                frame("report disclosure focused in keyboard mode") {
                    !activity.window.decorView.isInTouchMode && peerDisclosure.hasWindowFocus() &&
                        peerDisclosure.isFocused && action("Device reports") === peerDisclosure
                }
                peerEnter()
                frame("connected targets without automatic query") { f.model.state.value.peerReview?.candidates?.size == 1 }
                assertSame(peerDisclosure, action("Hide device reports"))
                assertTrue(action("Hide device reports").isFocused)
                assertEquals(0, f.gateway.peerChecks.size)
                assertNull(f.model.state.value.peerReview!!.selected)
                reveal("Check device")
                assertTrue(action("Check device").createAccessibilityNodeInfo().isEnabled.not())
                reveal("Work laptop")
                fun assertPeerNode(label: String, selected: Boolean) {
                    frame("rendered $label accessibility selection is $selected") {
                        val row = nodes().filterIsInstance<smallthingz.ui.components.NativeMaterialButtonView>()
                            .singleOrNull { it.label.getText() == label }
                        row?.createAccessibilityNodeInfo()?.isSelected == selected
                    }
                    val node = requireNotNull(action(label).createAccessibilityNodeInfo())
                    assertEquals("android.widget.Button", node.className.toString())
                    assertEquals(label, node.contentDescription?.toString())
                    assertEquals(selected, node.isSelected)
                    assertTrue(node.isEnabled && node.isClickable)
                    assertTrue(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
                }
                assertPeerNode("Work laptop", selected = false)
                assertTrue(action("Work laptop").requestFocus())
                frame("device choice focused") { action("Work laptop").isFocused && visible("Work laptop") }
                peerEnter()
                frame("explicit exact target selected") { f.model.state.value.peerReview?.selected == PEER }
                reveal("Work laptop")
                assertPeerNode("Work laptop", selected = true)
                click("Work laptop")
                assertEquals(0, f.gateway.peerChecks.size)
                reveal("Check device"); click("Check device")
                frame("original report pending") { f.model.state.value.peerPending && f.gateway.peerChecks.size == 1 }
                assertFalse(f.model.state.value.busy)
                reveal("Cancel check")
                assertTrue(action("Cancel check").requestFocus())
                frame("cancel remains reachable while waiting") { action("Cancel check").isFocused && visible("Cancel check") }
                assertTrue(action("Cancel check").touchBoundsInRoot.height >= 48f)
                capturePeer("checking-cancel")
                f.gateway.peerChecks.last().finish(ManagedPeerStatus.ReportedCompleted)
                frame("completed peer report") { f.model.state.value.peerReview?.receipt?.status == ManagedPeerStatus.ReportedCompleted }
                val counters = "Uploaded 2 · downloaded 3\nDeleted on that device 0 · deleted from shared data 1\nConflicts 0 · preserved local copies 1"
                reveal(counters)
                assertTrue(visible("Last local run completed"))
                reveal("Checked device: last reported sync age when reported: 25 seconds.")
                assertTrue(nodes().any { it is ParagraphView && it.getText().startsWith("Checked ") })
                capturePeer("completed")
                if (width == 900) {
                    reveal("Check device"); click("Check device")
                    frame("second explicit report") { f.gateway.peerChecks.size == 2 }
                    f.gateway.peerChecks.last().finish(ManagedPeerStatus.Unavailable)
                    frame("unavailable report") { f.model.state.value.peerReview?.receipt?.status == ManagedPeerStatus.Unavailable }
                    reveal("Report unavailable")
                    reveal("A comparison needs completed sync reports from both devices. A sync may still be running, or an app may not support reporting.")
                    assertTrue(visible("Report unavailable"))
                    assertTrue(visible("Comparison unavailable"))
                    assertFalse(nodes().any { hasText(it, counters) || hasText(it, "Last local run completed") })
                    capturePeer("unavailable")
                    reveal("Check device"); click("Check device")
                    frame("third explicit report") { f.gateway.peerChecks.size == 3 }
                    f.gateway.peerChecks.last().finish(ManagedPeerStatus.Unsupported)
                    frame("unsupported report") { f.model.state.value.peerReview?.receipt?.status == ManagedPeerStatus.Unsupported }
                    reveal("Reports are not supported by this device")
                    assertTrue(visible("Reports are not supported by this device"))
                }
                val queryCount = f.gateway.peerChecks.size
                f.gateway.peerCandidates = emptyList()
                assertTrue(f.model.refreshPeerDevices())
                frame("empty local inventory is not convergence") { f.model.state.value.peerReview?.candidates?.isEmpty() == true && !f.model.state.value.peerPending }
                reveal("No connected devices were found. Connect a device, then refresh this list.")
                reveal("Check device")
                assertTrue(action("Check device").createAccessibilityNodeInfo().isEnabled.not())
                assertEquals(queryCount, f.gateway.peerChecks.size)
                f.gateway.failPeerInventory = true
                assertTrue(f.model.refreshPeerDevices())
                frame("failed inventory is not proof of zero connected devices") {
                    nodes().any { hasText(it, "Device report unavailable. Refresh devices or check again.") } &&
                        nodes().none { hasText(it, "No connected devices were found. Connect a device, then refresh this list.") }
                }
                f.gateway.failPeerInventory = false
                assertEquals(queryCount, f.gateway.peerChecks.size)
                if (width == 480) {
                    f.gateway.peerCandidates = listOf(ManagedPeerCandidate(PEER, "Work laptop", true),
                        ManagedPeerCandidate(PEER.copy(accountPublicKey = "8".repeat(64), deviceId = "9".repeat(64)), "Work laptop", true))
                    assertTrue(f.model.refreshPeerDevices())
                    frame("ambiguous names require details") { f.model.state.value.peerReview?.candidates?.size == 2 && !f.model.state.value.peerPending }
                    assertFalse(f.model.selectPeer(PEER))
                    reveal("Device identity details"); click("Device identity details")
                    fontScale(2f)
                    val identity = "Account: ${PEER.accountPublicKey}\nDevice: ${PEER.deviceId}"
                    frame("large-text identity details") {
                        val target = nodes().singleOrNull { hasText(it, identity) }
                        (target as? ParagraphView)?.currentParagraph?.paragraphIntrinsics?.density?.fontScale == 2f
                    }
                    reveal(identity)
                    val accessibleLabel = (nodes().single { hasText(it, identity) } as ParagraphView).getText()
                    val target = action(accessibleLabel)
                    assertTrue(target.requestFocus())
                    frame("full identity target focused without corrective scroll") {
                        val actual = action(accessibleLabel)
                        val viewport = scroll().boundsInRoot
                        actual.isFocused && actual.positionInRoot.y >= viewport.top &&
                            actual.positionInRoot.y + actual.size.height <= viewport.bottom
                    }
                    val text = nodes().single { hasText(it, identity) }
                    val layouts = text.renderedParagraph()
                    val renderedIdentity = (text as ParagraphView).getText()
                    assertTrue(renderedIdentity == identity || renderedIdentity.endsWith("\n$identity"))
                    assertTrue(renderedLabelFailures(layouts, text.size, text.positionInRoot, text.boundsInRoot,
                        scroll().boundsInRoot, renderedIdentity).isEmpty())
                    capturePeer("identity-font2")
                    peerEnter()
                    frame("ambiguous target explicitly selected") { f.model.state.value.peerReview?.selected == PEER }
                    reveal(identity)
                    assertPeerNode(accessibleLabel, selected = true)
                    assertEquals(queryCount, f.gateway.peerChecks.size)
                    fontScale(null)
                }
                reveal("Hide device reports")
                val closingDisclosure = action("Hide device reports")
                assertTrue(closingDisclosure.requestFocus())
                frame("report close focused") { action("Hide device reports").isFocused }
                peerEnter()
                frame("report disclosure closed with no data mutation") { f.model.state.value.peerReview == null }
                assertSame(closingDisclosure, action("Device reports"))
                if (width != 480) assertSame(peerDisclosure, closingDisclosure)
                assertTrue(action("Device reports").isFocused)
                assertTrue(visible("Device reports"))
                assertEquals(0, f.gateway.actions)
                assertEquals(listOf(active), f.model.state.value.folders)
                for (label in listOf("Sync now", "Pause", "Review folder access", "Review preserved copies", "Details and removal")) {
                    reveal(label)
                    assertTrue("$label keeps a 48dp target", action(label).touchBoundsInRoot.height >= 48f)
                }
                val details = action("Details and removal") as smallthingz.ui.components.NativeMaterialButtonView
                assertFalse(activity.window.decorView.isInTouchMode)
                assertTrue(details.requestFocus())
                fun awaitDetails(label: String, state: String) {
                    val decor = activity.window.decorView
                    val viewport = scroll()
                    val minimum = requireNotNull(ui).dp(48f)
                    var previousBounds: android.graphics.Rect? = null
                    var previousScroll = -1
                    var observed = ""
                    try {
                        frame("settled keyboard and accessibility target for $label") {
                            val chain = generateSequence<View>(details) { it.parent as? View }
                            val layoutPending = chain.any { it.isLayoutRequested }
                            val location = IntArray(2)
                            details.getLocationOnScreen(location)
                            val full = android.graphics.Rect(location[0], location[1],
                                location[0] + details.width, location[1] + details.height)
                            val info = details.createAccessibilityNodeInfo()
                            val children = arrayListOf<View>()
                            details.addChildrenForAccessibility(children)
                            val named = info?.contentDescription?.toString() == label || children.any { hasText(it, label) }
                            val accessible = android.graphics.Rect()
                            info?.getBoundsInScreen(accessible)
                            val scrollY = viewport.scrollY
                            val focused = decor.findFocus() === details && details.hasWindowFocus()
                            val keyboard = !decor.isInTouchMode
                            val ready = decor.width == width && decor.height == height && !layoutPending &&
                                details.isAttachedToWindow && focused && keyboard &&
                                info != null && info.isFocused && info.isVisibleToUser && info.isEnabled &&
                                named && info.stateDescription?.toString() == state &&
                                info.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } &&
                                full.width() >= minimum && full.height() >= minimum && accessible == full
                            val settled = ready && full == previousBounds && scrollY == previousScroll
                            previousBounds = if (ready) full else null
                            previousScroll = scrollY
                            observed = "decor=${decor.width}x${decor.height}, viewport=${viewport.width}x${viewport.height}, " +
                                "scrollY=$scrollY, full=$full, accessible=$accessible, windowVisibility=${details.windowVisibility}, " +
                                "attached=${details.isAttachedToWindow}, shown=${details.isShown}, nodePresent=${info != null}, " +
                                "keyboard=$keyboard, focus=$focused, layoutPending=$layoutPending, " +
                                "label=${info?.contentDescription}, state=${info?.stateDescription}"
                            settled
                        }
                    } catch (failure: AssertionError) {
                        throw AssertionError("Details target failed to settle for $label: $observed", failure)
                    }
                }
                awaitDetails("Details and removal", "Collapsed")
                // Dispatch Enter to the real focused native button, not directly to its callback.
                var downFailure: Throwable? = null
                try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { downFailure = failure; throw failure }
                finally {
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { downFailure?.addSuppressed(failure) ?: throw failure }
                }
                // Rebinding the label is synchronous. The workspace reveals the focused
                // retained row on its next layout. Observe that placement without scrolling it.
                awaitDetails("Hide details", "Expanded")
                assertSame(details, action("Hide details"))
                assertTrue(action("Hide details").isFocused)
                assertEquals("Expanded", action("Hide details").createAccessibilityNodeInfo().stateDescription)
                reveal("Remove...")
                assertTrue(action("Remove...").touchBoundsInRoot.height >= 48f)
                // Dialog.show adds a separate window. Give that window the real session's
                // visible-on-add flag, including when the Activity already has keyboard focus.
                val visibilityKey = "robolectric.areWindowsMarkedVisible"
                val previousVisibility = System.setProperty(visibilityKey, "true")
                try {
                    click("Remove...")
                } finally {
                    if (previousVisibility == null) System.clearProperty(visibilityKey)
                    else System.setProperty(visibilityKey, previousVisibility)
                }
                val removalDialog = org.robolectric.shadows.ShadowDialog.getShownDialogs().single { it.isShowing }
                val removalDecor = requireNotNull(removalDialog.window).decorView
                frame("removal sheet exposes its complete Cancel accessibility target") {
                    // Sheet labels exist before the entrance motion brings the footer on screen.
                    val children = removalDecor.visibleDescendants()
                    val cancel = children.filterIsInstance<smallthingz.ui.components.NativeMaterialButtonView>()
                        .singleOrNull { it.label.getText() == "Cancel" } ?: return@frame false
                    val info = cancel.createAccessibilityNodeInfo() ?: return@frame false
                    val bounds = android.graphics.Rect().also(info::getBoundsInScreen)
                    val minimum = requireNotNull(ui).dp(48f)
                    removalDialog.isShowing && removalDecor.windowVisibility == View.VISIBLE &&
                        children.any { hasText(it, "Remove configuration") } &&
                        info.isVisibleToUser && info.isEnabled && info.isClickable && info.isFocusable &&
                        info.actionList.contains(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK) &&
                        bounds.width() == cancel.width && bounds.height() == cancel.height &&
                        bounds.width() >= minimum && bounds.height() >= minimum
                }
                assertEquals(0, f.gateway.actions)
                assertTrue(nodes().any { hasText(it, "Centeral will stop and join this folder's work before removing its saved configuration. Local files and Android folder access will be kept. This does not remove the application's shared data.") })
                assertSame(removalDecor, action("Cancel").rootView)
                click("Cancel")
                frame("cancel without removal") { nodes().none { hasText(it, "Remove configuration") } &&
                    org.robolectric.shadows.ShadowDialog.getShownDialogs().none { it.isShowing } }
                assertEquals(0, f.gateway.actions)
                assertEquals(listOf(active), f.model.state.value.folders)
                reveal("Hide details"); click("Hide details")
                frame("collapsed details") { nodes().any { hasText(it, "Details and removal") } }
                assertFalse(nodes().any { hasText(it, "Remove...") })
                // The original Active predicate can coexist with failed cleanup. Recovery
                // must remain available without suppressing Pause or the explicit retry.
                f.gateway.failAction = true
                assertTrue(f.model.act(active, ManagedFolderAction.Sync)); f.queue.drain()
                frame("recorded failed cleanup") { f.model.state.value.failedAttachment == active.attachmentId }
                for (label in listOf("Recover cleanup", "Sync now", "Pause", "Details and removal")) reveal(label)
                assertEquals(1, f.gateway.actions)
                assertTrue(f.model.state.value.error != null)
                val feedbackError = requireNotNull(f.model.state.value.error)
                reveal(feedbackError)
                val feedbackText = nodes().single { hasText(it, feedbackError) }
                val feedbackLayouts = feedbackText.renderedParagraph()
                assertTrue("Full folder feedback remains readable", renderedLabelFailures(feedbackLayouts,
                    feedbackText.size, feedbackText.positionInRoot, feedbackText.boundsInRoot, scroll().boundsInRoot, feedbackError).isEmpty())
                fun dismissFeedback() = action("Dismiss message")
                val dismiss = dismissFeedback()
                val feedbackViewport = scroll().boundsInRoot
                assertTrue(dismiss.touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density &&
                    dismiss.touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
                assertTrue(dismiss.touchBoundsInRoot.left >= feedbackViewport.left && dismiss.touchBoundsInRoot.right <= feedbackViewport.right &&
                    dismiss.touchBoundsInRoot.top >= feedbackViewport.top && dismiss.touchBoundsInRoot.bottom <= feedbackViewport.bottom)
                data class FeedbackFrame(val geometry: List<Any>, val pixelGeometry: List<Float>, val pixels: IntArray,
                    val readable: Boolean, val focused: Boolean, val diagnostic: String)
                val feedbackPixelBuffers = arrayOf(IntArray(0), IntArray(0))
                var feedbackPixelTurn = 0
                fun feedbackFrame(): FeedbackFrame {
                    // Draw before observing readiness: semantic focus alone can precede
                    // both the focus indication and the automatic bring-into-view work.
                    val view = requireNotNull(host)
                    // One owned raster per viewport. Repeated native Bitmap/Canvas
                    // allocation can accumulate in Robolectric while readiness polls.
                    val image = feedbackBitmap ?: android.graphics.Bitmap.createBitmap(view.width, view.height,
                        android.graphics.Bitmap.Config.ARGB_8888).also {
                        feedbackBitmap = it; feedbackCanvas = android.graphics.Canvas(it)
                    }
                    check(image.width == view.width && image.height == view.height)
                    image.eraseColor(android.graphics.Color.TRANSPARENT)
                    val canvas = requireNotNull(feedbackCanvas)
                    val savedCanvas = canvas.save()
                    try {
                        view.draw(canvas)
                        val text = nodes().single { hasText(it, feedbackError) }
                        val layouts = text.renderedParagraph()
                        val button = dismissFeedback()
                        val scrolling = scroll()
                        val viewport = scrolling.boundsInRoot.intersect(Rect(0f, 0f, view.width.toFloat(), view.height.toFloat()))
                        val position = button.positionInRoot
                        val bounds = Rect(position.x, position.y,
                            position.x + button.size.width, position.y + button.size.height)
                        fun contains(rect: Rect) = rect.width > 0f && rect.height > 0f &&
                            rect.left >= viewport.left && rect.right <= viewport.right &&
                            rect.top >= viewport.top && rect.bottom <= viewport.bottom
                        val touch = button.touchBoundsInRoot
                        val failures = renderedLabelFailures(layouts, text.size,
                            text.positionInRoot, text.boundsInRoot, viewport, feedbackError)
                        val complete = failures.isEmpty() && contains(bounds) && contains(touch) &&
                            touch.width >= 48f * activity.resources.displayMetrics.density &&
                            touch.height >= 48f * activity.resources.displayMetrics.density
                        val focused = button.isFocused
                        val geometry = listOf(button, text, text.positionInRoot, text.size, text.boundsInRoot,
                            bounds, touch, viewport, scrolling.scrollY, focused)
                        // Compare the same button-local region, not unrelated animated
                        // content or a different screen position after automatic scroll.
                        val left = kotlin.math.ceil(bounds.left).toInt()
                        val top = kotlin.math.ceil(bounds.top).toInt()
                        val right = kotlin.math.floor(bounds.right).toInt()
                        val bottom = kotlin.math.floor(bounds.bottom).toInt()
                        val pixels = if (left >= 0 && top >= 0 && right <= image.width && bottom <= image.height &&
                            right > left && bottom > top) {
                            val length = (right - left) * (bottom - top)
                            val slot = feedbackPixelTurn
                            feedbackPixelTurn = 1 - feedbackPixelTurn
                            if (feedbackPixelBuffers[slot].size != length) feedbackPixelBuffers[slot] = IntArray(length)
                            feedbackPixelBuffers[slot].also {
                                image.getPixels(it, 0, right - left, left, top, right - left, bottom - top)
                            }
                        } else IntArray(0)
                        val pixelGeometry = listOf((right - left).toFloat(), (bottom - top).toFloat(),
                            left - bounds.left, top - bounds.top)
                        return FeedbackFrame(geometry, pixelGeometry, pixels, complete, focused,
                            "geometry=$geometry; textFailures=$failures; complete=$complete; pixelCount=${pixels.size}; pixelGeometry=$pixelGeometry")
                    } finally { canvas.restoreToCount(savedCanvas) }
                }
                var previousFeedback: FeedbackFrame? = null
                var stableFeedbackFrames = 0
                var lastFeedback: FeedbackFrame? = null
                // The preceding reveal already proved full text/touch visibility.
                // Sample that unfocused state immediately: advancing frames can let
                // existing focus/scroll work move this already-visible baseline.
                val baselineFocus = nodes().filter { it.isFocused }.map {
                    "${it.javaClass.simpleName}: ${it.createAccessibilityNodeInfo()?.text}"
                }
                println("Feedback baseline focus context: $baselineFocus")
                val unfocusedFeedback = feedbackFrame().let { current ->
                    assertTrue("Unfocused feedback sample remains fully visible: ${current.diagnostic}",
                        current.readable && !current.focused)
                    current.copy(pixels = current.pixels.copyOf())
                }
                assertTrue(dismissFeedback().requestFocus())
                previousFeedback = null; stableFeedbackFrames = 0
                var changedFocusPixels = 0
                try {
                    frame("settled, fully visible feedback dismissal keyboard focus") {
                        val current = feedbackFrame()
                        val previous = previousFeedback
                        // A fractional translation can alter glyph antialiasing without
                        // drawing focus. Compare only equivalent raster sampling grids.
                        changedFocusPixels = if (current.pixelGeometry == unfocusedFeedback.pixelGeometry &&
                            current.pixels.size == unfocusedFeedback.pixels.size)
                            current.pixels.indices.count { current.pixels[it] != unfocusedFeedback.pixels[it] } else 0
                        stableFeedbackFrames = if (current.readable && current.focused && changedFocusPixels > 0 &&
                            previous != null && current.geometry == previous.geometry &&
                            current.pixels.contentEquals(previous.pixels)) stableFeedbackFrames + 1 else 0
                        previousFeedback = current; lastFeedback = current
                        stableFeedbackFrames >= 2
                    }
                } catch (failure: Throwable) {
                    try { println("Feedback focus failed: initial=${unfocusedFeedback.diagnostic}; final=${lastFeedback?.diagnostic}; " +
                        "changedFocusPixels=$changedFocusPixels; stableFrames=$stableFeedbackFrames") }
                    catch (diagnosticFailure: Throwable) { failure.addSuppressed(diagnosticFailure) }
                    throw failure
                }
                println("Feedback focus settled: initial=${unfocusedFeedback.diagnostic}; final=${lastFeedback?.diagnostic}; " +
                    "changedFocusPixels=$changedFocusPixels; stableFrames=$stableFeedbackFrames")
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { captureDirectory ->
                    val view = requireNotNull(host)
                    val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        view.draw(android.graphics.Canvas(image))
                        val output = java.io.File(captureDirectory).toPath().resolve("managed-feedback-focused-${width}x$height.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                    } finally { image.recycle() }
                }
                var dismissDownFailure: Throwable? = null
                try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { dismissDownFailure = failure; throw failure }
                finally {
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { dismissDownFailure?.addSuppressed(failure) ?: throw failure }
                }
                frame("feedback dismissed without changing the folder") { f.model.state.value.error == null &&
                    f.model.state.value.notice == null && nodes().none { hasText(it, feedbackError) } }
                assertEquals(active.attachmentId, f.model.state.value.failedAttachment)
                assertEquals(listOf(active), f.model.state.value.folders)
                assertEquals(1, f.gateway.actions)
                val completedAt = 1_700_000_000_000L
                val laterError = "managed_execution: the exact request is not currently approved"
                f.gateway.rows = listOf(active.copy(lastCompletedSyncMs = completedAt,
                    phase = ManagedLocalPhase.NeedsReview, lastSyncError = laterError))
                assertTrue(f.model.refresh()); f.queue.drain()
                val lastSynced = "Last synced ${java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                    java.text.DateFormat.SHORT).format(java.util.Date(completedAt))}"
                frame("recorded completion and later error") { nodes().any { hasText(it, lastSynced) } }
                reveal(lastSynced)
                val timestampNode = nodes().single { hasText(it, lastSynced) }
                val timestampLayouts = timestampNode.renderedParagraph()
                assertTrue("Recorded completion time is fully readable", renderedLabelFailures(timestampLayouts,
                    timestampNode.size, timestampNode.positionInRoot, timestampNode.boundsInRoot, scroll().boundsInRoot, lastSynced).isEmpty())
                assertTrue(nodes().first { hasText(it, laterError) }.positionInRoot.y < timestampNode.positionInRoot.y)
                assertEquals(1, f.gateway.actions)
                // A caller's newer stopping receipt is presentation only; the saved
                // row and its historical completion remain owned by the runtime.
                val saved = active.copy(lastCompletedSyncMs = completedAt)
                f.gateway.rows = listOf(saved)
                f.gateway.first = listOf(ManagedSyncRequestRecord.fromJson(active.request.toJson()
                    .put("revision", active.request.revision + 1).put("status", "stopping")))
                assertTrue(f.model.refresh()); f.queue.drain()
                reveal("Stopping needs attention")
                frame("caller cancellation visible after Refresh") { nodes().any { hasText(it, "Receive only") } }
                val healthLabel = nodes().first { hasText(it, "Stopping needs attention") }
                assertTrue("Attention is a distinct semantic heading", healthLabel.createAccessibilityNodeInfo().isHeading)
                val headingText = nodes().single { hasText(it, "Stopping needs attention") }
                headingText.renderedParagraph()
                assertEquals("Rendered heading uses the paired attention content color", renderedScheme.onErrorContainer,
                    headingText.renderedColor())
                val foreground = android.graphics.Color.luminance(renderedScheme.onErrorContainer)
                val background = android.graphics.Color.luminance(renderedScheme.errorContainer)
                assertTrue("Actual theme attention pair meets normal-text contrast", (maxOf(foreground, background) + .05f) /
                    (minOf(foreground, background) + .05f) >= 4.5f)
                assertFalse(nodes().any { hasText(it, "Sync now") || hasText(it, "Pause") || hasText(it, "Enabled") })
                reveal("Recover interrupted sync, then review this folder.")
                assertTrue(nodes().first { hasText(it, "Stopping needs attention") }.positionInRoot.y < nodes().first { hasText(it, "Recover interrupted sync, then review this folder.") }.positionInRoot.y)
                reveal("Recover interrupted sync")
                val recovery = action("Recover interrupted sync")
                assertTrue(recovery.touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density &&
                    recovery.touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
                assertTrue(recovery.isFocusable)
                assertTrue(recovery.requestFocus())
                frame("recovery keyboard focus") { action("Recover interrupted sync").isFocused }
                reveal(lastSynced)
                assertTrue(nodes().first { hasText(it, "Recover interrupted sync") }.positionInRoot.y <
                    nodes().first { hasText(it, lastSynced) }.positionInRoot.y)
                assertEquals(listOf(saved), f.model.state.value.folders)
                assertEquals(1, f.gateway.actions)
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { captureDirectory ->
                    val view = requireNotNull(host)
                    check(view.width in 1..900 && view.height in 1..800)
                    val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        view.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("managed-caller-stopping-${width}x$height.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                        println("Owned caller-stopping PNG: $output (${view.width}x${view.height})")
                    } finally { image.recycle() }
                }
                // Resolve this fixture's earlier synthetic UI-action failure first; an
                // actual failed local cleanup must keep its recovery affordance.
                f.gateway.failAction = false
                assertTrue(f.model.act(saved, ManagedFolderAction.Recover)); f.queue.drain()
                assertNull(f.model.state.value.failedAttachment)
                val stopped = saved.copy(phase = ManagedLocalPhase.Stopping, version = saved.version + 1,
                    lastSyncError = laterError,
                    request = ManagedSyncRequestRecord.fromJson(saved.request.toJson()
                        .put("revision", saved.request.revision + 2).put("status", "stopped")))
                f.gateway.rows = listOf(stopped); f.gateway.first = listOf(stopped.request)
                assertTrue(f.model.refresh()); f.queue.drain()
                reveal("Stopped")
                frame("terminal Stop retains configuration without a false recovery action") {
                    nodes().any { hasText(it, "Stopped") } && nodes().none { hasText(it, "Stopping needs attention") }
                }
                reveal("Configuration and access retained.")
                assertTrue(nodes().first { hasText(it, "Stopped") }.createAccessibilityNodeInfo().isHeading)
                assertTrue("Stopped direction remains visible", visible("Receive only"))
                assertFalse("The longer explanation stays in Details", nodes().any {
                    hasText(it, "Sync is stopped. Folder configuration and access are retained.") })
                assertFalse("Only the ineligible access action moves into Details",
                    managedFolderAccessEligible(requireNotNull(f.model.state.value.binding), stopped))
                assertFalse(nodes().any { hasText(it, "Review folder access") })
                assertFalse(nodes().any { hasText(it, "Sync now") || hasText(it, "Resume") ||
                    hasText(it, "Recover interrupted sync") || hasText(it, "Recover cleanup") })
                assertEquals(listOf(stopped), f.model.state.value.folders)
                assertEquals(saved.treeUri, stopped.treeUri)
                assertEquals(saved.lastCompletedSyncMs, stopped.lastCompletedSyncMs)
                assertEquals(2, f.gateway.actions)
                fun savedErrorUses(color: Int): Boolean {
                    val node = nodes().singleOrNull { hasText(it, laterError) } ?: return false
                    val layout = node.renderedParagraph()
                    return node.renderedColor() == color && renderedLabelFailures(layout,
                        node.size, node.positionInRoot, node.boundsInRoot, scroll().boundsInRoot, laterError).isEmpty()
                }
                val previousErrorSummary = "Previous sync error · See details"
                reveal(previousErrorSummary)
                assertTrue("Retained history is explicitly labelled", visible(previousErrorSummary))
                assertFalse("Raw historical diagnostic is behind the existing Details", nodes().any { hasText(it, laterError) })
                assertEquals(laterError, f.model.state.value.folders.single().lastSyncError)
                fun assertStoppedSummary() {
                    for (label in listOf(longName, longApp, "Stopped", "Receive only", "Configuration and access retained.", lastSynced)) {
                        reveal(label)
                        val text = nodes().single { hasText(it, label) }
                        val layouts = text.renderedParagraph()
                        assertEquals(stoppedFontScale ?: originalFontScale, layouts.paragraphIntrinsics.density.fontScale, 0f)
                        assertTrue("Stopped summary remains fully readable: $label", renderedLabelFailures(layouts,
                            text.size, text.positionInRoot, text.boundsInRoot, scroll().boundsInRoot, label).isEmpty())
                    }
                    for (label in listOf("Review preserved copies", "Details and removal")) {
                        reveal(label)
                        assertTrue("Stopped action stays directly reachable: $label", visible(label))
                        assertTrue(action(label).touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density &&
                            action(label).touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
                        val text = nodes().single { hasText(it, label) }
                        val layouts = text.renderedParagraph()
                        assertTrue("Stopped control label remains fully readable: $label", renderedLabelFailures(layouts,
                            text.size, text.positionInRoot, text.boundsInRoot, scroll().boundsInRoot, label).isEmpty())
                    }
                }
                assertStoppedSummary()
                fun captureStoppedHistory(label: String) {
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { captureDirectory ->
                        val view = requireNotNull(host)
                        val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            view.draw(android.graphics.Canvas(image))
                            val output = java.io.File(captureDirectory).toPath().resolve("$label-${width}x$height.png")
                            java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                java.nio.file.StandardOpenOption.WRITE).use {
                                check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                            println("Owned stopped-retained PNG: $output (${view.width}x${view.height})")
                        } finally { image.recycle() }
                    }
                }
                captureStoppedHistory("managed-caller-stopped-retained")
                fun toggleStoppedDetails(from: String, to: String) {
                    reveal(from)
                    val toggle = action(from)
                    assertTrue(toggle.requestFocus())
                    frame("stopped Details owns keyboard focus") {
                        action(from).isFocused && visible(from)
                    }
                    var downFailure: Throwable? = null
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { downFailure = failure; throw failure }
                    finally {
                        try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                        catch (failure: Throwable) { downFailure?.addSuppressed(failure) ?: throw failure }
                    }
                    frame("stopped Details toggled without corrective scrolling") { nodes().any { hasText(it, to) } }
                    assertSame(toggle, action(to))
                    assertTrue(action(to).isFocused)
                    assertTrue("Focused disclosure remains visible immediately after toggle", visible(to))
                    assertEquals(2, f.gateway.actions)
                    assertEquals(listOf(stopped), f.model.state.value.folders)
                }
                fun assertStoppedAccessDisabled() {
                    val label = "Review folder access"
                    reveal(label)
                    val button = action(label)
                    val info = requireNotNull(button.createAccessibilityNodeInfo())
                    assertTrue("Stopped access review is visible to accessibility", info.isVisibleToUser)
                    assertFalse("Access review retains its original eligibility guard inside Details", info.isEnabled)
                    assertFalse(info.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
                    assertFalse(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
                }
                toggleStoppedDetails("Details and removal", "Hide details")
                assertTrue(nodes().any { hasText(it, "Sync is stopped. Folder configuration and access are retained.") })
                assertTrue(nodes().first { hasText(it, laterError) }.positionInRoot.y >=
                    action("Hide details").positionInRoot.y + action("Hide details").size.height)
                assertStoppedAccessDisabled()
                reveal(laterError)
                frame("full retained error is historical inside Details") { savedErrorUses(renderedScheme.muted) }
                assertEquals(laterError, f.model.state.value.folders.single().lastSyncError)
                reveal(lastSynced)
                assertTrue(visible(lastSynced))
                reveal(laterError)
                captureStoppedHistory("managed-caller-stopped-details")
                toggleStoppedDetails("Hide details", "Details and removal")
                assertFalse(nodes().any { hasText(it, laterError) || hasText(it, "Remove...") || hasText(it, "Review folder access") })
                fun settleStoppedFontScale(scale: Float?) {
                    fontScale(scale)
                    val expectedScale = scale ?: originalFontScale
                    frame("stopped card laid out at font scale $expectedScale") {
                        val text = nodes().singleOrNull { hasText(it, "Stopped") }
                        (text as? ParagraphView)?.currentParagraph?.paragraphIntrinsics?.density?.fontScale == expectedScale
                    }
                }
                // Only this changed resting card is repeated at large text; earlier
                // active/recovery stages and their original captures remain unchanged.
                settleStoppedFontScale(2f)
                assertStoppedSummary()
                reveal(previousErrorSummary)
                assertTrue(visible(previousErrorSummary))
                captureStoppedHistory("managed-caller-stopped-retained-font2")
                toggleStoppedDetails("Details and removal", "Hide details")
                assertStoppedAccessDisabled()
                reveal(laterError)
                frame("large-text full retained error remains readable") { savedErrorUses(renderedScheme.muted) }
                captureStoppedHistory("managed-caller-stopped-details-font2")
                toggleStoppedDetails("Hide details", "Details and removal")
                assertFalse(nodes().any { hasText(it, laterError) || hasText(it, "Remove...") || hasText(it, "Review folder access") })
                settleStoppedFontScale(null)
                // A fresh local recovery failure takes priority over the clean Stop
                // receipt without erasing the earlier saved sync error.
                f.gateway.failAction = true
                assertTrue(f.model.act(stopped, ManagedFolderAction.Recover)); f.queue.drain()
                frame("local failure debt is retained") {
                    f.model.state.value.failedAttachment == stopped.attachmentId &&
                        nodes().none { hasText(it, previousErrorSummary) || hasText(it, "Previous sync error") }
                }
                reveal("Recover interrupted sync")
                assertFalse(action("Recover interrupted sync").createAccessibilityNodeInfo().isEnabled.not())
                assertTrue("A new recovery failure restores the original explanation", nodes().any {
                    hasText(it, "Sync is stopped. Folder configuration and access are retained.") })
                assertTrue(nodes().any { hasText(it, "Review folder access") })
                assertFalse(nodes().any { hasText(it, "Configuration and access retained.") })
                reveal(laterError)
                frame("saved error keeps warning treatment during unresolved cleanup") { savedErrorUses(renderedScheme.error) }
                assertEquals(listOf(stopped), f.model.state.value.folders)
                assertEquals(3, f.gateway.actions)
                assertEquals("Native stop outcome unknown", f.model.state.value.error)
            } catch (failure: Throwable) {
                primaryFailure = failure
                throw failure
            } finally {
                var cleanupFailure: Throwable? = null
                for (cleanup in listOf<() -> Unit>(
                    { feedbackCanvas = null; feedbackBitmap?.recycle(); feedbackBitmap = null },
                    { closeWorkspace() }, { closeUi() }, { closeController() },
                    { RuntimeEnvironment.setFontScale(originalFontScale) }, { instrumentation.setInTouchMode(previousTouch) },
                    { org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS) },
                    { org.robolectric.shadows.ShadowChoreographer.setFrameDelay(delay) },
                    { org.robolectric.shadows.ShadowChoreographer.setPaused(paused) },
                )) try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
                cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
            }
        }
    }


    @Test fun completedActivityReadsSavedFailureAndDoesNotReplayAnyAction() = fixture { f ->
        f.gateway.rows = listOf(row().copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "Actual receive failed"))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertEquals("Actual receive failed", f.model.state.value.folders.single().lastSyncError)
        assertEquals(1, f.gateway.savedReads)
        assertEquals(0, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun newerActivityCancelsOldCompletionReadAndCannotReceiveItsSavedRows() = fixture { f ->
        val oldGate = CompletableDeferred<Unit>()
        f.gateway.savedGate = oldGate
        f.gateway.rows = listOf(row().copy(lastSyncError = "Old result"))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals(1, f.gateway.savedReads)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.gateway.savedGate = null
        f.gateway.rows = listOf(row().copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "New result"))
        oldGate.complete(Unit)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals("New result", f.model.state.value.folders.single().lastSyncError)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun completionReadCannotOverwriteAnInterveningModelOperation() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        val oldGate = CompletableDeferred<Unit>()
        f.gateway.savedGate = oldGate
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals(1, f.gateway.savedReads)
        val original = f.model.state.value.folders.single()
        f.gateway.rows = listOf(original.copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "New operation result"))
        assertTrue(f.model.act(original, ManagedFolderAction.Pause)); f.queue.drain()
        assertEquals("New operation result", f.model.state.value.folders.single().lastSyncError)
        f.gateway.savedGate = null
        oldGate.complete(Unit)
        f.queue.drain()
        assertEquals(2, f.gateway.savedReads)
        assertEquals("New operation result", f.model.state.value.folders.single().lastSyncError)
        assertEquals(1, f.gateway.actions)
    }

    @Test fun activitySubscriptionRejectsOldOwnerAndOldNonceAfterReplacement() = fixture { f ->
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        val next = BINDING.copy(nonce = "e".repeat(32))
        f.gateway.actual = next
        assertTrue(f.model.refresh()); f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        f.gateway.activities.value = ManagedCycleActivity(next, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.activities.value = ManagedCycleActivity(next, ID)
        f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun activityCountsStayWithTheOriginalRunAndAccount() = fixture { f ->
        val active = ManagedCycleActivity(BINDING, ID)
        f.gateway.activities.value = active
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle?.progress)
        val counts = ManagedFolderRunProgress(2, 5)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, progress = counts, cycle = active.cycle)
        f.queue.drain()
        assertEquals(counts, f.model.state.value.activeCycle?.progress)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false, cycle = active.cycle)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle?.progress)
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, progress = counts, cycle = active.cycle)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun stoppingTheModelObserverDoesNotStopOrEraseRuntimeActivity() = fixture { f ->
        val active = ManagedCycleActivity(BINDING, ID)
        f.gateway.activities.value = active
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.scope.cancel(); f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertSame(active, f.gateway.activities.value)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun cancellationAfterCommittedApprovalKeepsTheApprovedNoticeAndCannotReplayPicker() = fixture { f ->
        f.gateway.cancelStart = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
        assertEquals(ManagedLocalPhase.Active, f.model.state.value.folders.single().phase)
        assertEquals("Folder approved.", f.model.state.value.notice)
        assertTrue(f.model.state.value.error!!.contains("Synthetic initial-start cancellation"))
        assertFalse(f.model.state.value.busy)
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
    }

    @Test fun committedApprovalSurvivesOwnerReplacementBeforeFirstStartWithoutPickerReplay() = fixture { f ->
        f.gateway.replaceOwnerAfterApproval = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
        assertEquals(ManagedLocalPhase.Active, f.model.state.value.folders.single().phase)
        assertTrue(f.model.state.value.notice!!.startsWith("Folder approved, but first sync could not start:"))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
    }

    @Test fun busyRuntimeDefersWithoutClaimingFirstSyncStartedOrQueued() = fixture { f ->
        f.gateway.startResult = ManagedInitialSync.DeferredBusy
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertFalse(f.model.state.value.busy)
        assertTrue(f.model.state.value.notice!!.contains("wait for automatic background sync"))
        assertFalse(f.model.state.value.notice!!.contains("started"))
        assertEquals(1, f.gateway.starts)
    }

    @Test fun uncertainApprovalNeverDispatchesFirstCycle() = fixture { f ->
        f.gateway.failApprovalAfterReserve = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
        assertEquals(ManagedLocalPhase.ApprovalPending, f.model.state.value.folders.single().phase)
    }

    @Test fun replacedOwnerRejectsOriginalPickerBeforeAnyGrantOrApproval() = fixture { f ->
        val selection = f.select()
        f.model.bind(OWNER.copy(accountGeneration = 2))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertNull(f.model.state.value.picker)
    }

    @Test fun missingProcessTokenIsNotReconstructedFromRestoredActivityText() = fixture { f ->
        val selection = f.select()
        val replacement = ManagedFoldersUiModel(f.gateway, f.scope)
        replacement.bind(OWNER)
        assertTrue(replacement.refresh())
        f.queue.drain()
        assertFalse(replacement.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        f.model.cancelPicker(selection.token)
    }

    @Test fun duplicatePickerDeliveryCannotRepeatApprovalEvenWhileFirstCallIsQueued() = fixture { f ->
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertFalse(f.model.state.value.busy)
    }

    @Test fun temporarilyUnknownActivityOwnerStillValidatesRetainedPickerAndKeepsAcceptedWork() = fixture { f ->
        val selection = f.select()
        f.model.bind(null)
        assertEquals(selection, f.model.state.value.picker)
        f.gateway.gate = CompletableDeferred()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertTrue(f.model.state.value.busy)
        f.model.bind(null)
        assertTrue(f.model.state.value.busy)
        assertFalse(f.model.refresh())
        f.gateway.gate!!.complete(Unit)
        f.queue.drain()
        assertFalse(f.model.state.value.busy)
        assertEquals(1, f.gateway.approvals)
        assertNotNull(f.model.state.value.notice)
    }

    @Test fun changedRetainedNonceRejectsPickerWithoutInvokingGrantBoundary() = fixture { f ->
        val selection = f.select()
        f.gateway.actual = BINDING.copy(nonce = "e".repeat(32))
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertNotNull(f.model.state.value.error)
        assertNull(f.model.state.value.picker)
    }

    @Test fun uncertainApprovalExposesDurableReservationWithoutAutomaticReplay() = fixture { f ->
        f.gateway.failApprovalAfterReserve = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(ManagedLocalPhase.ApprovalPending, f.model.state.value.folders.single().phase)
        assertNotNull(f.model.state.value.error)
        assertTrue(f.model.refresh())
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.model.state.value.folders.size)
    }

    @Test fun cancelledSelectionDoesNotAcquirePermissionAndCannotBeReplayed() = fixture { f ->
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, null, 0))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertFalse(f.model.state.value.busy)
    }

    @Test fun failedFolderActionKeepsExactRecoveryTargetAndDoesNotRetryOnRefresh() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.failAction = true
        assertTrue(f.model.act(f.gateway.rows.single(), ManagedFolderAction.Remove))
        f.queue.drain()
        assertEquals(ID, f.model.state.value.failedAttachment)
        assertEquals(1, f.gateway.actions)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.actions)
        assertEquals(ID, f.model.state.value.failedAttachment)
    }

    @Test fun paginationKeepsExactRequestsAndCursorWithoutTreatingEmptyFilteredPageAsComplete() = fixture { f ->
        f.gateway.first = (1L..8L).map { request(sequence = it) }
        f.gateway.second = listOf(request(sequence = 9))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(8, f.model.state.value.requests.size)
        assertEquals(8L, f.model.state.value.nextPage!!.sequence)
        assertTrue(f.model.loadMore()); f.queue.drain()
        assertEquals((1L..9L).toList(), f.model.state.value.requests.map { it.operationId.sequence })
        assertNull(f.model.state.value.nextPage)
    }

    @Test fun mixedAccountStoreAndFailedActionReloadExposeOnlyCurrentAccountWithoutDeletingOthers() = fixture { f ->
        val wire = request().toJson()
        wire.getJSONObject("intent").put("expected_account", "9".repeat(64))
        val foreignRequest = ManagedSyncRequestRecord.fromJson(wire)
        val foreign = row().copy(attachmentId = "e".repeat(32), request = foreignRequest)
        f.gateway.rows = listOf(row(), foreign)
        f.gateway.first = listOf(request(), foreignRequest)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(listOf(ID), f.model.state.value.folders.map { it.attachmentId })
        assertEquals(listOf(request()), f.model.state.value.requests)
        assertThrows(IllegalStateException::class.java) {
            f.model.beginApproval(foreignRequest, "Wrong account", ManagedSyncMode.ReceiveOnly)
        }
        f.gateway.failAction = true
        assertTrue(f.model.act(row(), ManagedFolderAction.Remove)); f.queue.drain()
        assertEquals(listOf(ID), f.model.state.value.folders.map { it.attachmentId })
        assertEquals(listOf(row(), foreign), f.gateway.rows)
        // A full raw page belonging to another account still advances its cursor.
        f.gateway.first = (1L..8L).map { request(account = foreignRequest.intent.expectedAccount, sequence = it) }
        val later = request(sequence = 9)
        f.gateway.second = listOf(later)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.requests.isEmpty())
        assertNotNull(f.model.state.value.nextPage)
        assertTrue(f.model.loadMore()); f.queue.drain()
        assertEquals(listOf(later), f.model.state.value.requests)
    }

    @Test fun preservedCopyReviewIsBoundToExactRowAndNeverDispatchesSyncOrRemoval() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        val review = checkNotNull(f.model.state.value.copyReview)
        assertEquals(row(), review.row)
        assertEquals("saved-copy.txt", review.details.copies.single().savedName)
        assertEquals(0, f.gateway.actions)
        assertEquals(0, f.gateway.approvals)
        f.model.hideCopies()
        assertNull(f.model.state.value.copyReview)
    }

    @Test fun staleAccountCompletionCannotRevealPreviousFoldersCopyLocations() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.gate = CompletableDeferred()
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.gate!!.complete(Unit); f.queue.drain()
        assertNull(f.model.state.value.copyReview)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun mismatchedCopyBindingIsRejectedWithoutInventingCleanupDebt() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.wrongCopyBinding = true
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        assertNull(f.model.state.value.copyReview)
        assertNotNull(f.model.state.value.error)
        assertNull(f.model.state.value.failedAttachment)
        assertEquals(0, f.gateway.actions)
    }

    private class QueueDispatcher : CoroutineDispatcher() {
        private val queue = ArrayDeque<Runnable>()
        val pendingCount: Int get() = queue.size
        override fun dispatch(context: CoroutineContext, block: Runnable) { queue.addLast(block) }
        fun drain() { while (queue.isNotEmpty()) queue.removeFirst().run() }
    }
    private class FakeGateway : ManagedFoldersGateway {
        val activities = MutableStateFlow<ManagedCycleActivity?>(null)
        override suspend fun activity(binding: ManagedNativeBinding) = activities
        var savedReads = 0
        var savedGate: CompletableDeferred<Unit>? = null
        var actual = BINDING
        var first = listOf(request())
        var second = emptyList<ManagedSyncRequestRecord>()
        var rows = emptyList<ManagedAttachment>()
        var approvals = 0
        var actions = 0
        var actionGate: CompletableDeferred<Unit>? = null
        var peerCandidates = listOf(ManagedPeerCandidate(PEER, "Work laptop", false))
        val peerChecks = mutableListOf<FakePeerCheck>()
        var losePeerOutcome = false
        var failPeerInventory = false
        override suspend fun peerCandidates(binding: ManagedNativeBinding, row: ManagedAttachment, cancelled: Deferred<Unit>): List<ManagedPeerCandidate> {
            check(!failPeerInventory) { "Fixture inventory unavailable" }
            return peerCandidates
        }
        override suspend fun startPeerCheck(binding: ManagedNativeBinding, row: ManagedAttachment, target: ManagedPeerTarget): ManagedPeerCheck =
            FakePeerCheck(ManagedPeerQuery(peerChecks.size.toLong() + 1, binding, "7".repeat(32), row.request, target), losePeerOutcome)
                .also(peerChecks::add)
        var gate: CompletableDeferred<Unit>? = null
        var failApprovalAfterReserve = false
        var starts = 0
        var replaceOwnerAfterApproval = false
        var cancelStart = false
        var startResult = ManagedInitialSync.Started
        var failAction = false
        var wrongCopyBinding = false
        var copySnapshot: ((ManagedFolderEngineBinding) -> ManagedPreservedCopies)? = null
        override suspend fun binding(owner: ManagedFoldersOwner) = actual.takeIf {
            it.account == owner.account && it.accountGeneration == owner.accountGeneration && it.providerGeneration == owner.providerGeneration
        }
        override suspend fun page(binding: ManagedNativeBinding, after: ManagedPageCursor?) =
            ManagedFoldersPage(rows, if (after == null) first else second)
        override suspend fun saved(binding: ManagedNativeBinding): List<ManagedAttachment> {
            savedReads++
            val snapshot = rows
            savedGate?.await()
            return snapshot
        }
        override suspend fun preservedCopies(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedPreservedCopies {
            gate?.await()
            val local = ManagedFolderEngineBinding(if (wrongCopyBinding) "e".repeat(32) else row.attachmentId,
                row.request.appId, binding.account, row.request.operationId.namespace, row.request.operationId.sequence,
                row.request.intent.descriptor.setId, row.treeUri, row.localName, SyncMode.ReceiveOnly)
            return copySnapshot?.invoke(local) ?: ManagedPreservedCopies(local, true, 1, 1000, false,
                listOf(ManagedPreservedCopy("document.txt", "saved-copy.txt", false, "replace")))
        }
        override suspend fun approve(selection: ManagedApprovalSelection, uri: Uri, flags: Int): ManagedAttachment {
            approvals++
            gate?.await()
            rows = listOf(row())
            if (failApprovalAfterReserve) error("Native approval reply lost after durable root reservation")
            val pending = rows.single()
            val approvedRequest = ManagedSyncRequestRecord.fromJson(pending.request.toJson()
                .put("revision", pending.request.revision + 1)
                .put("status", ManagedSyncStatus.Approved.wire)
                .put("attachment_id", pending.attachmentId)
                .put("selected_mode", pending.mode.wire))
            val approved = pending.copy(request = approvedRequest, phase = ManagedLocalPhase.Active,
                version = pending.version + 1)
            rows = listOf(approved)
            if (replaceOwnerAfterApproval) actual = BINDING.copy(nonce = "e".repeat(32))
            return approved
        }
        override suspend fun startApproved(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedInitialSync {
            starts++
            if (cancelStart) throw CancellationException("Synthetic initial-start cancellation")
            check(binding == actual) { "The original owner is unavailable" }
            return startResult
        }
        override suspend fun decline(binding: ManagedNativeBinding, request: ManagedSyncRequestRecord) { error("Not part of this fixture") }
        override suspend fun act(binding: ManagedNativeBinding, row: ManagedAttachment, action: ManagedFolderAction): String? {
            actions++
            actionGate?.await()
            if (failAction) error("Native stop outcome unknown")
            return "Done"
        }
    }
    private class FakePeerCheck(val query: ManagedPeerQuery, private val loseOutcome: Boolean) : ManagedPeerCheck {
        private val completed = CompletableDeferred<ManagedPeerObservation>()
        var cancellations = 0
        var reconciliations = 0
        override fun cancel() { cancellations++ }
        override suspend fun await(): ManagedPeerObservation {
            if (loseOutcome) error("Synthetic original reply loss")
            return completed.await()
        }
        override suspend fun reconcile(): ManagedPeerObservation {
            reconciliations++
            return if (completed.isCompleted) completed.await() else ManagedPeerObservation(false, null)
        }
        fun finish(status: ManagedPeerStatus) {
            val reported = status in setOf(ManagedPeerStatus.ReportedRunning, ManagedPeerStatus.ReportedCompleted)
            val receipt = ManagedPeerReceipt(query, status, if (reported) 25_000 else null, if (reported) 12 else null,
                0, if (status == ManagedPeerStatus.ReportedCompleted) ManagedPeerCounts(2, 3, 0, 1, 0, 1) else null,
                android.os.SystemClock.elapsedRealtime())
            completed.complete(ManagedPeerObservation(true, receipt))
        }
    }
    private class Fixture : AutoCloseable {
        val queue = QueueDispatcher()
        val scope = CoroutineScope(SupervisorJob() + queue)
        val gateway = FakeGateway()
        val model = ManagedFoldersUiModel(gateway, scope)
        init { model.bind(OWNER); check(model.refresh()); queue.drain() }
        fun select() = model.beginApproval(model.state.value.requests.single(), "Extension data", ManagedSyncMode.ReceiveOnly)
        override fun close() {
            gateway.gate?.complete(Unit); gateway.savedGate?.complete(Unit); gateway.actionGate?.complete(Unit)
            gateway.peerChecks.forEach { it.finish(ManagedPeerStatus.Cancelled) }
            queue.drain(); scope.cancel(); queue.drain()
        }
    }
    private fun fixture(block: (Fixture) -> Unit) = Fixture().use(block)
    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val ID = "d".repeat(32)
        private val OWNER = ManagedFoldersOwner(ACCOUNT, 1, "f".repeat(64))
        private val BINDING = ManagedNativeBinding(ACCOUNT, 1, OWNER.providerGeneration, "1".repeat(32))
        private val URI = Uri.parse("content://owned.fixture/tree/one")
        private val PEER = ManagedPeerTarget(ACCOUNT, "6".repeat(64), 4)
        private fun activeRow() = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 1)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        private fun row() = ManagedAttachment(ID, request(), URI.toString(), "Extension data",
            ManagedSyncMode.ReceiveOnly, ManagedLocalPhase.ApprovalPending, 1)
        private fun request(account: String = ACCOUNT, sequence: Long = 1): ManagedSyncRequestRecord {
            val app = "example.extension"
            val set = "c".repeat(32)
            val bundle = JSONArray()
            listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Extension")))
            }
            val intent = JSONObject().put("expected_account", account).put("expected_bundle", bundle)
                .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                    .put("descriptor", JSONObject().put("set_id", set).put("name", "Extension")))
                .put("suggested_name", "Extension data")
            return ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", app)
                .put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", sequence))
                .put("intent", intent).put("revision", 0).put("status", "pending")
                .put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
        }
    }
}


private fun View.visibleDescendants(): Sequence<View> = sequence {
    if (visibility == View.VISIBLE) {
        yield(this@visibleDescendants)
        val group = this@visibleDescendants as? ViewGroup
        if (group != null) for (child in group.children) yieldAll(child.visibleDescendants())
    }
}

private fun View.buttonOrSelf() = generateSequence(this) { it.parent as? View }
    .firstOrNull { it is smallthingz.ui.components.NativeMaterialButtonView } ?: this

private val View.size get() = IntSize(width, height)
private val View.positionInRoot: Offset get() {
    val location = IntArray(2)
    getLocationInWindow(location)
    val content = rootView.findViewById<ViewGroup>(android.R.id.content)
    val origin = IntArray(2)
    content?.getChildAt(0)?.getLocationInWindow(origin)
    return Offset((location[0] - origin[0]).toFloat(), (location[1] - origin[1]).toFloat())
}

private val View.boundsInRoot: Rect get() {
    val clip = android.graphics.Rect()
    if (!getLocalVisibleRect(clip)) return Rect.Zero
    // Android returns the local visible rect in scrolled content coordinates.
    // getLocationInWindow locates the View itself and already includes ancestor scrolling.
    clip.offset(-scrollX, -scrollY)
    val origin = positionInRoot
    return Rect(origin.x + clip.left, origin.y + clip.top, origin.x + clip.right, origin.y + clip.bottom)
}

private val View.touchBoundsInRoot: Rect get() {
    val origin = positionInRoot
    return Rect(origin.x, origin.y, origin.x + width, origin.y + height)
}

private fun View.renderedParagraph() = checkNotNull((this as ParagraphView).currentParagraph)
private fun View.renderedColor() = checkNotNull((this as ParagraphView).createOriginalSemanticsParagraph())
    .intrinsics.style.color.toArgb()
