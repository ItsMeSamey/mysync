package com.smallthingz.centeral.managedsync

import com.smallthingz.centeralsync.ManagedFolderRunProgress

import androidx.compose.ui.graphics.luminance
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
            val controller = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
            val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
            val delay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
            var host: androidx.compose.ui.platform.ComposeView? = null
            val composition = com.smallthingz.centeral.OwnedComposeFixture(controller.get(), "ManagedFoldersWorkspace")
            var feedbackBitmap: android.graphics.Bitmap? = null
            var feedbackCanvas: android.graphics.Canvas? = null
            var primaryFailure: Throwable? = null
            lateinit var labelMeasurer: androidx.compose.ui.text.TextMeasurer
            lateinit var renderedScheme: androidx.compose.material3.ColorScheme
            val stoppedFontScale = androidx.compose.runtime.mutableStateOf<Float?>(null)
            var originalFontScale = Float.NaN
            fun roots(view: android.view.View): List<androidx.compose.ui.platform.ViewRootForTest> = buildList {
                fun visit(current: android.view.View) {
                    if (current is androidx.compose.ui.platform.ViewRootForTest) add(current)
                    if (current is android.view.ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
                }
                visit(view)
            }
            fun views() = listOf(controller.get().window.decorView) +
                org.robolectric.shadows.ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
            fun nodes(unmerged: Boolean = false): List<androidx.compose.ui.semantics.SemanticsNode> = buildList {
                fun visit(node: androidx.compose.ui.semantics.SemanticsNode) { add(node); node.children.forEach(::visit) }
                views().flatMap(::roots).forEach { visit(if (unmerged) it.semanticsOwner.unmergedRootSemanticsNode else it.semanticsOwner.rootSemanticsNode) }
            }
            fun hasText(node: androidx.compose.ui.semantics.SemanticsNode, label: String) =
                node.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Text) &&
                    node.config[androidx.compose.ui.semantics.SemanticsProperties.Text].any { it.text == label }
            fun action(label: String) = nodes().single { hasText(it, label) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.OnClick) }
            fun click(label: String) { assertTrue(requireNotNull(action(label).config[androidx.compose.ui.semantics.SemanticsActions.OnClick].action).invoke()) }
            fun renderedLabelFailures(
                layout: androidx.compose.ui.text.TextLayoutResult,
                textSize: androidx.compose.ui.unit.IntSize,
                position: androidx.compose.ui.geometry.Offset,
                clippedNode: androidx.compose.ui.geometry.Rect,
                viewport: androidx.compose.ui.geometry.Rect,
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
                if (layout.didOverflowHeight || layout.multiParagraph.didExceedMaxLines || layout.lineCount == 0 ||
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
                        androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                        org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
                        looperNanos += System.nanoTime() - stageStarted
                        stageStarted = System.nanoTime()
                        views().forEach { view ->
                            view.measure(android.view.View.MeasureSpec.makeMeasureSpec(width, android.view.View.MeasureSpec.EXACTLY),
                                android.view.View.MeasureSpec.makeMeasureSpec(height, android.view.View.MeasureSpec.EXACTLY))
                            view.layout(0, 0, width, height)
                            roots(view).forEach { it.measureAndLayoutForTest() }
                        }
                        layoutNanos += System.nanoTime() - stageStarted
                        stageStarted = System.nanoTime()
                        val reached = ready()
                        predicateNanos += System.nanoTime() - stageStarted
                        if (reached) return
                        Thread.sleep(2)
                    } while (System.nanoTime() < deadline)
                    fail("Managed folder workspace did not reach $label at ${width}x$height; ${composition.diagnostics()}")
                } catch (failure: Throwable) {
                    try {
                        val current = f.model.state.value
                        val decor = controller.get().window.decorView
                        val ownRoots = roots(decor)
                        val semantics = nodes()
                        val recomposers = ownRoots.mapNotNull { root ->
                            generateSequence(root.view) { it.parent as? android.view.View }.map {
                                it.getTag(androidx.compose.ui.R.id.androidx_compose_ui_view_composition_context)
                            }.filterIsInstance<androidx.compose.runtime.Recomposer>().firstOrNull()
                        }.distinct()
                        val knownLabels = listOf("No pending requests.", "Managed for your apps", "Requests", "Saved folders",
                            "Updating app folders...", "Finishing the current folder operation...", "Enabled", "Syncing...",
                            "Requests are unavailable until the account is ready.", "Updating requests...",
                            "Requests could not be checked. Refresh to try again.", "Refresh to load requests.", "No pending requests found so far.")
                        println("Managed frame failure: stage=$label viewport=${width}x$height frames=$frames " +
                            "elapsedMs=${(System.nanoTime() - started) / 1_000_000} queueMs=${queueNanos / 1_000_000} " +
                            "looperMs=${looperNanos / 1_000_000} layoutMs=${layoutNanos / 1_000_000} predicateMs=${predicateNanos / 1_000_000} " +
                            "modelOwnerMatches=${current.owner == OWNER} bindingMatches=${current.binding == BINDING} " +
                            "activeAttachment=${current.activeAttachmentId != null} requestedFontScale=${stoppedFontScale.value} " +
                            "busy=${current.busy} picker=${current.picker != null} requests=${current.requests.size} folders=${current.folders.size} " +
                            "errorPresent=${current.error != null} noticePresent=${current.notice != null} queuePending=${f.queue.pendingCount} " +
                            "expectedEmptyLabel=${managedRequestsEmptyMessage(OWNER, current)} " +
                            "fixtureActions=${f.gateway.actions} approvals=${f.gateway.approvals} starts=${f.gateway.starts} " +
                            "attached=${host?.isAttachedToWindow} host=${host?.width}x${host?.height} " +
                            "viewFocus=${host?.hasFocus()} windowFocus=${decor.hasWindowFocus()} " +
                            "rootCount=${ownRoots.size} rootSizes=${ownRoots.take(2).map { it.view.width to it.view.height }} " +
                            "recomposers=${recomposers.take(2).map { it.currentState.value }} " +
                            "scrollRanges=${semantics.filter { it.config.contains(androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange) }
                                .map { it.config[androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange] }
                                .map { listOf(it.value(), it.maxValue()) }} " +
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
            fun scroll() = nodes().single { it.config.contains(androidx.compose.ui.semantics.SemanticsActions.ScrollBy) &&
                it.config.contains(androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange) }
            fun visible(label: String): Boolean {
                val node = nodes().firstOrNull { hasText(it, label) } ?: return false
                val viewport = scroll().boundsInRoot
                return node.size.width > 0 && node.size.height > 0 && node.positionInRoot.y >= viewport.top - .5f &&
                    node.positionInRoot.y + node.size.height <= viewport.bottom + .5f
            }
            fun reveal(label: String) {
                repeat(12) {
                    if (visible(label)) return
                    val target = nodes().firstOrNull { hasText(it, label) }
                    val scrolling = scroll()
                    val beforeScroll = scrolling.config[androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange].value()
                    val delta = target?.let { it.positionInRoot.y - scrolling.boundsInRoot.center.y } ?: (height / 3f)
                    assertTrue(requireNotNull(scrolling.config[androidx.compose.ui.semantics.SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    frame("scroll progress for $label") {
                        // Lazy-list semantic ranges are not pixel offsets. Once this
                        // target is composed, wait for its actual full visible bounds.
                        visible(label) || (target == null &&
                            scroll().config[androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange].value() != beforeScroll)
                    }
                }
                assertTrue("$label remains fully reachable at ${width}x$height", visible(label))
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
                val activity = controller.setup().visible().get()
                host = androidx.compose.ui.platform.ComposeView(activity).also { view ->
                    composition.install(view)
                    activity.setContentView(view)
                    view.setContent {
                        val density = androidx.compose.ui.platform.LocalDensity.current
                        androidx.compose.runtime.SideEffect { originalFontScale = density.fontScale }
                        androidx.compose.runtime.CompositionLocalProvider(androidx.compose.ui.platform.LocalDensity provides
                            (stoppedFontScale.value?.let { androidx.compose.ui.unit.Density(density.density, it) } ?: density)) {
                            com.smallthingz.centeral.CenteralTheme(if (width == 900)
                                com.smallthingz.centeral.ThemeMode.Dark else com.smallthingz.centeral.ThemeMode.Light) {
                                val measurer = androidx.compose.ui.text.rememberTextMeasurer()
                                val scheme = androidx.compose.material3.MaterialTheme.colorScheme
                                androidx.compose.runtime.SideEffect { labelMeasurer = measurer; renderedScheme = scheme }
                                ManagedFoldersWorkspaceContent(OWNER, f.model, appName = { longApp })
                            }
                        }
                    }
                }
                frame("settled real model") { nodes().any { hasText(it, "No pending requests.") } }
                if (width == 320) {
                    val progressLabel = "Syncing · 123 of 456 file actions"
                    stoppedFontScale.value = 2f
                    val cycle = ManagedCycleActivity(BINDING, ID)
                    f.gateway.activities.value = cycle
                    frame("active cycle without a counted plan") { f.model.state.value.activeAttachmentId == ID }
                    reveal("Syncing...")
                    assertFalse(nodes().any { hasText(it, progressLabel) })
                    f.gateway.activities.value = ManagedCycleActivity(BINDING, ID,
                        progress = ManagedFolderRunProgress(123, 456), cycle = cycle.cycle)
                    frame("active local file counts") { nodes().any { hasText(it, progressLabel) } }
                    reveal(progressLabel)
                    val text = nodes(true).single { hasText(it, progressLabel) &&
                        it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(text.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    val layout = layouts.single()
                    assertEquals(2f, layout.layoutInput.density.fontScale, 0f)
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
                        val label = nodes(true).single { hasText(it, message) &&
                            it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val copyLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(label.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(copyLayouts))
                        val copyLayout = copyLayouts.single()
                        assertEquals(2f, copyLayout.layoutInput.density.fontScale, 0f)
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
                assertFalse(nodes().any { it.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Text) &&
                    it.config[androidx.compose.ui.semantics.SemanticsProperties.Text].any { text -> text.text.startsWith("Last synced ") } })
                for (label in listOf(longName, longApp)) {
                    reveal(label)
                    val node = nodes(true).single { hasText(it, label) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(node.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    val layout = layouts.single()
                    val lineFailures = renderedLabelFailures(layout, node.size, node.positionInRoot, node.boundsInRoot, scroll().boundsInRoot, label)
                    var evidenceFailure: Throwable? = null
                    var diagnostic = ""
                    if (lineFailures.isNotEmpty()) {
                        try {
                            diagnostic = buildString {
                                append("label=$label; renderedFailures=$lineFailures; requestedViewport=${width}x$height; ")
                                append("host=${host.width}x${host.height}; density=${activity.resources.displayMetrics.density}; ")
                                append("fontScale=${activity.resources.configuration.fontScale}; constraints=${layout.layoutInput.constraints}; ")
                                append("size=${layout.size}; nodeSize=${node.size}; position=${node.positionInRoot}; clippedBounds=${node.boundsInRoot}; ")
                                append("scrollViewport=${scroll().boundsInRoot}; paragraph=${layout.multiParagraph.width}x${layout.multiParagraph.height}; ")
                                append("overflowWidth=${layout.didOverflowWidth}; overflowHeight=${layout.didOverflowHeight}; ")
                                append("exceededMaxLines=${layout.multiParagraph.didExceedMaxLines}; lineCount=${layout.lineCount}; ")
                                append("maxLines=${layout.layoutInput.maxLines}; softWrap=${layout.layoutInput.softWrap}; ")
                                append("fontSize=${layout.layoutInput.style.fontSize}; lineHeight=${layout.layoutInput.style.lineHeight}; ")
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
                        val truncated = labelMeasurer.measure(
                            text = androidx.compose.ui.text.AnnotatedString(label), style = layout.layoutInput.style,
                            overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis, maxLines = 1,
                            constraints = androidx.compose.ui.unit.Constraints(maxWidth = 80),
                        )
                        assertTrue("An ellipsized rendered label must be rejected",
                            renderedLabelFailures(truncated, truncated.size, node.positionInRoot, node.boundsInRoot, scroll().boundsInRoot, label).isNotEmpty())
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
                val peerInput = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                    roots(activity.window.decorView).single(), "getInputModeManager")
                assertTrue(peerInput.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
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
                val peerDisclosure = action("Device reports").id
                assertTrue(requireNotNull(action("Device reports").config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("report disclosure focused") { action("Device reports").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] }
                peerEnter()
                frame("connected targets without automatic query") { f.model.state.value.peerReview?.candidates?.size == 1 }
                assertEquals(peerDisclosure, action("Hide device reports").id)
                assertTrue(action("Hide device reports").config[androidx.compose.ui.semantics.SemanticsProperties.Focused])
                assertEquals(0, f.gateway.peerChecks.size)
                assertNull(f.model.state.value.peerReview!!.selected)
                reveal("Check device")
                assertTrue(action("Check device").config.contains(androidx.compose.ui.semantics.SemanticsProperties.Disabled))
                reveal("Work laptop")
                assertTrue(requireNotNull(action("Work laptop").config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("device choice focused") { action("Work laptop").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] && visible("Work laptop") }
                peerEnter()
                frame("explicit exact target selected") { f.model.state.value.peerReview?.selected == PEER }
                assertEquals(0, f.gateway.peerChecks.size)
                reveal("Check device"); click("Check device")
                frame("original report pending") { f.model.state.value.peerPending && f.gateway.peerChecks.size == 1 }
                assertFalse(f.model.state.value.busy)
                reveal("Cancel check")
                assertTrue(requireNotNull(action("Cancel check").config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("cancel remains reachable while waiting") { action("Cancel check").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] && visible("Cancel check") }
                assertTrue(action("Cancel check").touchBoundsInRoot.height >= 48f)
                capturePeer("checking-cancel")
                f.gateway.peerChecks.last().finish(ManagedPeerStatus.ReportedCompleted)
                frame("completed peer report") { f.model.state.value.peerReview?.receipt?.status == ManagedPeerStatus.ReportedCompleted }
                val counters = "Uploaded 2 · downloaded 3\nDeleted on that device 0 · deleted from shared data 1\nConflicts 0 · preserved local copies 1"
                reveal(counters)
                assertTrue(visible("Last local run completed"))
                reveal("Checked device: last reported sync age when reported: 25 seconds.")
                assertTrue(nodes().any { it.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Text) &&
                    it.config[androidx.compose.ui.semantics.SemanticsProperties.Text].any { text -> text.text.startsWith("Checked ") } })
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
                assertTrue(action("Check device").config.contains(androidx.compose.ui.semantics.SemanticsProperties.Disabled))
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
                    stoppedFontScale.value = 2f
                    val identity = "Account: ${PEER.accountPublicKey}\nDevice: ${PEER.deviceId}"
                    frame("large-text identity details") {
                        val target = nodes(true).singleOrNull { hasText(it, identity) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        target?.config?.get(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult)?.action?.invoke(layouts) == true &&
                            layouts.singleOrNull()?.layoutInput?.density?.fontScale == 2f
                    }
                    reveal(identity)
                    val target = nodes().single { hasText(it, identity) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.OnClick) }
                    assertTrue(requireNotNull(target.config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                    frame("full identity target focused without corrective scroll") {
                        val actual = nodes().single { hasText(it, identity) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.OnClick) }
                        val viewport = scroll().boundsInRoot
                        actual.config[androidx.compose.ui.semantics.SemanticsProperties.Focused] && actual.positionInRoot.y >= viewport.top &&
                            actual.positionInRoot.y + actual.size.height <= viewport.bottom
                    }
                    val text = nodes(true).single { hasText(it, identity) && it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(text.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    assertTrue(renderedLabelFailures(layouts.single(), text.size, text.positionInRoot, text.boundsInRoot, scroll().boundsInRoot, identity).isEmpty())
                    capturePeer("identity-font2")
                    peerEnter()
                    frame("ambiguous target explicitly selected") { f.model.state.value.peerReview?.selected == PEER }
                    assertEquals(queryCount, f.gateway.peerChecks.size)
                    stoppedFontScale.value = null
                }
                reveal("Hide device reports")
                assertTrue(requireNotNull(action("Hide device reports").config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("report close focused") { action("Hide device reports").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] }
                peerEnter()
                frame("report disclosure closed with no data mutation") { f.model.state.value.peerReview == null }
                assertEquals(peerDisclosure, action("Device reports").id)
                assertTrue(action("Device reports").config[androidx.compose.ui.semantics.SemanticsProperties.Focused])
                assertTrue(visible("Device reports"))
                assertEquals(0, f.gateway.actions)
                assertEquals(listOf(active), f.model.state.value.folders)
                for (label in listOf("Sync now", "Pause", "Review folder access", "Review preserved copies", "Details and removal")) {
                    reveal(label)
                    assertTrue("$label keeps a 48dp target", action(label).touchBoundsInRoot.height >= 48f)
                }
                val details = action("Details and removal")
                val root = roots(activity.window.decorView).single()
                val input = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                assertTrue(requireNotNull(details.config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("Details keyboard focus") { action("Details and removal").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] }
                // Dispatch Enter to the real focused Compose button, not directly to its callback.
                var downFailure: Throwable? = null
                try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { downFailure = failure; throw failure }
                finally {
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { downFailure?.addSuppressed(failure) ?: throw failure }
                }
                frame("expanded Details") { nodes().any { hasText(it, "Hide details") } }
                assertEquals(details.id, action("Hide details").id)
                assertTrue(action("Hide details").config[androidx.compose.ui.semantics.SemanticsProperties.Focused])
                assertEquals("Expanded", action("Hide details").config[androidx.compose.ui.semantics.SemanticsProperties.StateDescription])
                reveal("Remove...")
                assertTrue(action("Remove...").touchBoundsInRoot.height >= 48f)
                click("Remove...")
                frame("unchanged removal confirmation") { nodes().any { hasText(it, "Remove configuration") } }
                assertEquals(0, f.gateway.actions)
                assertTrue(nodes().any { hasText(it, "Centeral will stop and join this folder's work before removing its saved configuration. Local files and Android folder access will be kept. This does not remove the application's shared data.") })
                click("Cancel")
                frame("cancel without removal") { org.robolectric.shadows.ShadowDialog.getShownDialogs().none { it.isShowing } }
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
                val feedbackText = nodes(true).single { hasText(it, feedbackError) &&
                    it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                val feedbackLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(feedbackText.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(feedbackLayouts))
                assertTrue("Full folder feedback remains readable", renderedLabelFailures(feedbackLayouts.single(),
                    feedbackText.size, feedbackText.positionInRoot, feedbackText.boundsInRoot, scroll().boundsInRoot, feedbackError).isEmpty())
                fun dismissFeedback() = nodes().single { node ->
                    node.config.contains(androidx.compose.ui.semantics.SemanticsProperties.ContentDescription) &&
                        "Dismiss message" in node.config[androidx.compose.ui.semantics.SemanticsProperties.ContentDescription] &&
                        node.config.contains(androidx.compose.ui.semantics.SemanticsActions.OnClick) }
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
                        val text = nodes(true).single { hasText(it, feedbackError) &&
                            it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(text.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val button = dismissFeedback()
                        val scrolling = scroll()
                        val viewport = scrolling.boundsInRoot.intersect(androidx.compose.ui.geometry.Rect(0f, 0f, view.width.toFloat(), view.height.toFloat()))
                        val position = button.positionInRoot
                        val bounds = androidx.compose.ui.geometry.Rect(position.x, position.y,
                            position.x + button.size.width, position.y + button.size.height)
                        fun contains(rect: androidx.compose.ui.geometry.Rect) = rect.width > 0f && rect.height > 0f &&
                            rect.left >= viewport.left && rect.right <= viewport.right &&
                            rect.top >= viewport.top && rect.bottom <= viewport.bottom
                        val touch = button.touchBoundsInRoot
                        val failures = renderedLabelFailures(layouts.single(), text.size,
                            text.positionInRoot, text.boundsInRoot, viewport, feedbackError)
                        val complete = failures.isEmpty() && contains(bounds) && contains(touch) &&
                            touch.width >= 48f * activity.resources.displayMetrics.density &&
                            touch.height >= 48f * activity.resources.displayMetrics.density
                        val focused = button.config[androidx.compose.ui.semantics.SemanticsProperties.Focused]
                        val geometry = listOf(button.id, text.id, text.positionInRoot, text.size, text.boundsInRoot,
                            bounds, touch, viewport, scrolling.config[androidx.compose.ui.semantics.SemanticsProperties.VerticalScrollAxisRange].value(), focused)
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
                val baselineFocus = nodes().filter { it.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Focused) &&
                    it.config[androidx.compose.ui.semantics.SemanticsProperties.Focused] }.take(4).map { node ->
                    val labels = if (node.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Text))
                        node.config[androidx.compose.ui.semantics.SemanticsProperties.Text].take(2).map { it.text.take(80) } else emptyList()
                    val descriptions = if (node.config.contains(androidx.compose.ui.semantics.SemanticsProperties.ContentDescription))
                        node.config[androidx.compose.ui.semantics.SemanticsProperties.ContentDescription].take(2).map { it.take(80) } else emptyList()
                    "id=${node.id}; labels=$labels; descriptions=$descriptions"
                }
                println("Feedback baseline focus context: $baselineFocus")
                val unfocusedFeedback = feedbackFrame().let { current ->
                    assertTrue("Unfocused feedback sample remains fully visible: ${current.diagnostic}",
                        current.readable && !current.focused)
                    current.copy(pixels = current.pixels.copyOf())
                }
                assertTrue(requireNotNull(dismissFeedback().config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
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
                val timestampNode = nodes(true).single { hasText(it, lastSynced) &&
                    it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                val timestampLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(timestampNode.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(timestampLayouts))
                assertTrue("Recorded completion time is fully readable", renderedLabelFailures(timestampLayouts.single(),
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
                assertTrue("Attention is a distinct semantic heading", healthLabel.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Heading))
                val headingText = nodes(true).single { hasText(it, "Stopping needs attention") &&
                    it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                val headingLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(headingText.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(headingLayouts))
                assertEquals("Rendered heading uses the paired attention content color", renderedScheme.onErrorContainer,
                    headingLayouts.single().layoutInput.style.color)
                val foreground = renderedScheme.onErrorContainer.luminance()
                val background = renderedScheme.errorContainer.luminance()
                assertTrue("Actual theme attention pair meets normal-text contrast", (maxOf(foreground, background) + .05f) /
                    (minOf(foreground, background) + .05f) >= 4.5f)
                assertFalse(nodes().any { hasText(it, "Sync now") || hasText(it, "Pause") || hasText(it, "Enabled") })
                reveal("Recover interrupted sync, then review this folder.")
                assertTrue(nodes().first { hasText(it, "Stopping needs attention") }.positionInRoot.y < nodes().first { hasText(it, "Recover interrupted sync, then review this folder.") }.positionInRoot.y)
                reveal("Recover interrupted sync")
                val recovery = action("Recover interrupted sync")
                assertTrue(recovery.touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density &&
                    recovery.touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
                assertTrue(recovery.config.contains(androidx.compose.ui.semantics.SemanticsActions.RequestFocus))
                assertTrue(requireNotNull(recovery.config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                frame("recovery keyboard focus") { action("Recover interrupted sync").config[androidx.compose.ui.semantics.SemanticsProperties.Focused] }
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
                assertTrue(nodes().first { hasText(it, "Stopped") }.config.contains(androidx.compose.ui.semantics.SemanticsProperties.Heading))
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
                fun savedErrorUses(color: androidx.compose.ui.graphics.Color): Boolean {
                    val node = nodes(true).singleOrNull { hasText(it, laterError) &&
                        it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) } ?: return false
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    if (node.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action?.invoke(layouts) != true) return false
                    val layout = layouts.singleOrNull() ?: return false
                    return layout.layoutInput.style.color == color && renderedLabelFailures(layout,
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
                        // Same unmerged, exact-text + layout-action lookup used for the
                        // original full-name checks; merged parent copies are excluded.
                        val text = nodes(true).single { hasText(it, label) &&
                            it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(text.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        assertEquals(stoppedFontScale.value ?: originalFontScale, layouts.single().layoutInput.density.fontScale, 0f)
                        assertTrue("Stopped summary remains fully readable: $label", renderedLabelFailures(layouts.single(),
                            text.size, text.positionInRoot, text.boundsInRoot, scroll().boundsInRoot, label).isEmpty())
                    }
                    for (label in listOf("Review preserved copies", "Details and removal")) {
                        reveal(label)
                        assertTrue("Stopped action stays directly reachable: $label", visible(label))
                        assertTrue(action(label).touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density &&
                            action(label).touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
                        val text = nodes(true).single { hasText(it, label) &&
                            it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(text.config[androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        assertTrue("Stopped control label remains fully readable: $label", renderedLabelFailures(layouts.single(),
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
                    assertTrue(requireNotNull(toggle.config[androidx.compose.ui.semantics.SemanticsActions.RequestFocus].action).invoke())
                    frame("stopped Details owns keyboard focus") {
                        action(from).config[androidx.compose.ui.semantics.SemanticsProperties.Focused] && visible(from)
                    }
                    var downFailure: Throwable? = null
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { downFailure = failure; throw failure }
                    finally {
                        try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                        catch (failure: Throwable) { downFailure?.addSuppressed(failure) ?: throw failure }
                    }
                    frame("stopped Details toggled without corrective scrolling") { nodes().any { hasText(it, to) } }
                    assertEquals(toggle.id, action(to).id)
                    assertTrue(action(to).config[androidx.compose.ui.semantics.SemanticsProperties.Focused])
                    assertTrue("Focused disclosure remains visible immediately after toggle", visible(to))
                    assertEquals(2, f.gateway.actions)
                    assertEquals(listOf(stopped), f.model.state.value.folders)
                }
                toggleStoppedDetails("Details and removal", "Hide details")
                assertTrue(nodes().any { hasText(it, "Sync is stopped. Folder configuration and access are retained.") })
                assertTrue("Access review retains its original eligibility guard inside Details",
                    action("Review folder access").config.contains(androidx.compose.ui.semantics.SemanticsProperties.Disabled))
                assertTrue(nodes().first { hasText(it, laterError) }.positionInRoot.y >=
                    action("Hide details").positionInRoot.y + action("Hide details").size.height)
                reveal(laterError)
                frame("full retained error is historical inside Details") { savedErrorUses(renderedScheme.onSurfaceVariant) }
                assertEquals(laterError, f.model.state.value.folders.single().lastSyncError)
                reveal(lastSynced)
                assertTrue(visible(lastSynced))
                reveal(laterError)
                captureStoppedHistory("managed-caller-stopped-details")
                toggleStoppedDetails("Hide details", "Details and removal")
                assertFalse(nodes().any { hasText(it, laterError) || hasText(it, "Remove...") || hasText(it, "Review folder access") })
                fun settleStoppedFontScale(scale: Float?) {
                    stoppedFontScale.value = scale
                    val expectedScale = scale ?: originalFontScale
                    frame("stopped card laid out at font scale $expectedScale") {
                        val text = nodes(true).singleOrNull { hasText(it, "Stopped") &&
                            it.config.contains(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult) }
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        text?.config?.get(androidx.compose.ui.semantics.SemanticsActions.GetTextLayoutResult)?.action?.invoke(layouts) == true &&
                            layouts.singleOrNull()?.layoutInput?.density?.fontScale == expectedScale
                    }
                }
                // Only this changed resting card is repeated at large text; earlier
                // active/recovery stages and their original captures remain unchanged.
                try {
                    settleStoppedFontScale(2f)
                    assertStoppedSummary()
                    reveal(previousErrorSummary)
                    assertTrue(visible(previousErrorSummary))
                    captureStoppedHistory("managed-caller-stopped-retained-font2")
                    toggleStoppedDetails("Details and removal", "Hide details")
                    assertTrue(action("Review folder access").config.contains(androidx.compose.ui.semantics.SemanticsProperties.Disabled))
                    reveal(laterError)
                    frame("large-text full retained error remains readable") { savedErrorUses(renderedScheme.onSurfaceVariant) }
                    captureStoppedHistory("managed-caller-stopped-details-font2")
                    toggleStoppedDetails("Hide details", "Details and removal")
                    assertFalse(nodes().any { hasText(it, laterError) || hasText(it, "Remove...") || hasText(it, "Review folder access") })
                } finally {
                    stoppedFontScale.value = null
                }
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
                assertFalse(action("Recover interrupted sync").config.contains(androidx.compose.ui.semantics.SemanticsProperties.Disabled))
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
                    { host?.disposeComposition() }, { controller.close() },
                    { composition.close() },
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
