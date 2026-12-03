package com.smallthingz.centeralsync

import android.content.Context
import android.content.res.Configuration
import androidx.activity.compose.setContent
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.TextRange
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import android.content.pm.ProviderInfo
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModelProvider
import androidx.startup.AppInitializer
import androidx.work.WorkManager
import androidx.work.WorkManagerInitializer
import java.io.File
import java.time.Duration
import java.nio.file.Files
import java.nio.file.StandardOpenOption.CREATE_NEW
import java.nio.file.StandardOpenOption.WRITE
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.BeforeClass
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

/**
 * Measures the actual Activity's expanded empty state with standard and enlarged text.
 * CENTERAL_SYNC_RENDER_DIR optionally retains rendered frames and geometry.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w320dp-h480dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class EmptyStateFabGeometryTest {
    companion object {
        private var captureDirectory: File? = null

        @JvmStatic @BeforeClass fun prepareCaptureDirectory() {
            captureDirectory = System.getenv("CENTERAL_SYNC_RENDER_DIR")?.let { value ->
                require(value.isNotBlank()) { "CENTERAL_SYNC_RENDER_DIR must not be blank" }
                File(value).canonicalFile.also { directory ->
                    require(directory.isDirectory) { "Capture directory must already exist: $directory" }
                    val entries = requireNotNull(directory.list()) { "Cannot read capture directory: $directory" }
                    require(entries.isEmpty()) { "Capture directory must be empty: $directory" }
                }
            }
        }
    }

    @Test @Config(qualifiers = "w520dp-h480dp-mdpi")
    fun completedViewsWrapAndRemainReachableAtMinimumWidthAndLargeText() {
        val originalQualifiers = RuntimeEnvironment.getQualifiers()
        try {
            for (width in listOf(520, 320)) {
                for ((font, dark) in listOf(1f to false, 2f to true)) {
                    RuntimeEnvironment.setQualifiers("w${width}dp-h480dp-${if (dark) "night" else "notnight"}-mdpi")
                    val controller = Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
                    try {
                        val activity = controller.setup().visible().get()
                        assertEquals(width, activity.resources.configuration.screenWidthDp)
                        assertEquals(480, activity.resources.configuration.screenHeightDp)
                        assertEquals(if (dark) Configuration.UI_MODE_NIGHT_YES else Configuration.UI_MODE_NIGHT_NO,
                            activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK)
                        assertEquals(1f, activity.resources.displayMetrics.density, 0f)
                        val decor = activity.window.decorView
                        val view = NativeCompletedView(ManagedFolderRunBundle("owned.sync", "1".repeat(32),
                            "a".repeat(64), "b".repeat(64), "c".repeat(64)), 1, SyncMode.SendReceive, "d".repeat(64), 2)
                        val now = android.os.SystemClock.elapsedRealtime()
                        val peerTarget = NativeFolderPeerTarget("0123456789abcdef".repeat(4), "fedcba9876543210".repeat(4), 1L)
                        val checkedTargets = mutableListOf<NativeFolderPeerTarget>()
                        val completed = NativePeerCompletedView("e".repeat(64), "f".repeat(64),
                            "Owned laptop with a long descriptive device name", view.copy(mode = SyncMode.ReceiveOnly), 9000, 40, now)
                        val running = NativePeerCompletedView(peerTarget.accountPublicKey, peerTarget.deviceId,
                            "Owned connected device", null, 42000, 40, now, runningWhenChecked = true,
                            actionCounts = NativePeerActionCounts(1, 2))
                        val details = NativeCompletedDetails(view, now, listOf(completed, running), targets = listOf(peerTarget))
                        val shown = androidx.compose.runtime.mutableStateOf(details)
                        activity.setContent {
                            androidx.compose.runtime.CompositionLocalProvider(androidx.compose.ui.platform.LocalDensity provides androidx.compose.ui.unit.Density(1f, font)) {
                                val density = androidx.compose.ui.platform.LocalDensity.current
                                assertEquals(1f, density.density, 0f)
                                assertEquals(font, density.fontScale, 0f)
                                assertEquals(width, androidx.compose.ui.platform.LocalConfiguration.current.screenWidthDp)
                                com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme {
                                    androidx.compose.material3.Surface {
                                        androidx.compose.foundation.layout.Column(androidx.compose.ui.Modifier.fillMaxSize()
                                            .verticalScroll(androidx.compose.foundation.rememberScrollState())) {
                                            NativeCompletedViewsDetails(shown.value, enabled = true, check = { checkedTargets += it })
                                        }
                                    }
                                }
                            }
                        }
                        awaitFrame(decor, "completed view details width $width font $font", width = width, height = 480) {
                            roots(decor).flatMap(::unmergedNodes).any { node -> node.config.getOrNull(SemanticsProperties.Text)
                                ?.any { it.text == "Last completed syncs match" } == true }
                        }
                        assertEquals(width, decor.width)
                        assertEquals(480, decor.height)
                        val root = roots(decor).single()
                        val captureName = if (width == 520) "completed-views-minimum-font${font.toInt()}.png"
                            else "completed-views-320dp-font${font.toInt()}.png"
                        for (node in unmergedNodes(root).filter { it.config.contains(SemanticsActions.GetTextLayoutResult) }) {
                            val results = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                            assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(results))
                            val layout = results.single()
                            val diagnostic = "Completed view width=$width font=$font dark=$dark node=${node.id} " +
                                "text=${layout.layoutInput.text.text} nodeSize=${node.size} bounds=${node.boundsInRoot} " +
                                "resultSize=${layout.size} constraints=${layout.layoutInput.constraints} " +
                                "density=${layout.layoutInput.density} softWrap=${layout.layoutInput.softWrap} " +
                                "maxLines=${layout.layoutInput.maxLines} overflow=${layout.layoutInput.overflow} " +
                                "paragraph=${layout.multiParagraph.width}x${layout.multiParagraph.height} " +
                                "widthOverflow=${layout.didOverflowWidth} heightOverflow=${layout.didOverflowHeight} " +
                                "exceededMaxLines=${layout.multiParagraph.didExceedMaxLines} " +
                                (0 until layout.lineCount).joinToString(prefix = "lines=[", postfix = "]") { line ->
                                    "$line:left=${layout.getLineLeft(line)},right=${layout.getLineRight(line)}," +
                                        "top=${layout.getLineTop(line)},bottom=${layout.getLineBottom(line)}," +
                                        "start=${layout.getLineStart(line)},end=${layout.getLineEnd(line)}," +
                                        "ellipsized=${layout.isLineEllipsized(line)}"
                                }
                            try {
                                // Simple-text semantics rebuilds the paragraph at parent constraints;
                                // bind complete text/ink geometry to its actual measured node instead.
                                assertEquals(diagnostic, listOf(layout.layoutInput.text.text),
                                    node.config[SemanticsProperties.Text].map { it.text })
                                assertEquals(diagnostic, node.size, layout.size)
                                assertTrue(diagnostic, node.positionInRoot.x >= -.5f &&
                                    node.positionInRoot.x + node.size.width <= width + .5f)
                                assertFalse(diagnostic, layout.didOverflowHeight)
                                assertFalse(diagnostic, layout.multiParagraph.didExceedMaxLines)
                                assertTrue(diagnostic, layout.lineCount > 0)
                                assertEquals(diagnostic, 0, layout.getLineStart(0))
                                assertEquals(diagnostic, layout.layoutInput.text.length, layout.getLineEnd(layout.lineCount - 1))
                                for (line in 0 until layout.lineCount) {
                                    assertFalse(diagnostic, layout.isLineEllipsized(line))
                                    assertTrue(diagnostic, layout.getLineLeft(line) >= -.5f &&
                                        layout.getLineRight(line) <= node.size.width + .5f &&
                                        layout.getLineTop(line) >= -.5f &&
                                        layout.getLineBottom(line) <= node.size.height + .5f)
                                }
                                for (offset in layout.layoutInput.text.indices) {
                                    val bounds = layout.getBoundingBox(offset)
                                    assertTrue(diagnostic, bounds.left >= -.5f && bounds.right <= node.size.width + .5f &&
                                        bounds.top >= -.5f && bounds.bottom <= node.size.height + .5f)
                                }
                            } catch (failure: AssertionError) {
                                println("Completed view capture role=failed-layout-assertion, not post-scroll-success; file=$captureName; $diagnostic")
                                try { saveImage(captureDirectory, captureName, decor) }
                                catch (captureFailure: Throwable) { failure.addSuppressed(captureFailure) }
                                throw failure
                            }
                        }
                        // Exercise the actual multiline choice, not just already-returned reports.
                        val accountLabel = "Account: ${peerTarget.accountPublicKey}"
                        val deviceLabel = "Device: ${peerTarget.deviceId}"
                        fun peerChoice() = semanticNodes(root).single { node ->
                            node.config.contains(SemanticsActions.OnClick) &&
                                node.config.getOrNull(SemanticsProperties.Text)?.any { it.text == accountLabel } == true
                        }
                        val peerScroll = semanticNodes(root).single { it.config.contains(SemanticsActions.ScrollBy) }
                        val scrollBy = requireNotNull(peerScroll.config[SemanticsActions.ScrollBy].action)
                        assertTrue(scrollBy.invoke(0f, peerChoice().positionInRoot.y - peerScroll.boundsInRoot.top))
                        awaitFrame(decor, "full peer identity visible width $width font $font", width = width, height = 480) {
                            root.measureAndLayoutForTest()
                            val node = peerChoice()
                            node.positionInRoot.y >= -.5f && node.positionInRoot.y + node.size.height <= 480.5f
                        }
                        assertTrue(peerChoice().touchBoundsInRoot.height >= 48f)
                        assertFalse(peerChoice().config[SemanticsProperties.Selected])
                        for (label in listOf(accountLabel, deviceLabel)) {
                            val node = unmergedNodes(root).single { it.config.getOrNull(SemanticsProperties.Text)
                                ?.any { text -> text.text == label } == true && it.config.contains(SemanticsActions.GetTextLayoutResult) }
                            val results = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                            assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(results))
                            val layout = results.single()
                            assertEquals(label, layout.layoutInput.text.text)
                            assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                            assertFalse(layout.multiParagraph.didExceedMaxLines)
                            assertValidVisible(Rect(node.positionInRoot.x, node.positionInRoot.y,
                                node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height), width, 480)
                        }
                        // Pixels are required too: rectangular semantics alone cannot detect rounded-shape clipping.
                        saveImage(captureDirectory, "completed-peer-identity-${width}dp-font${font.toInt()}.png", decor)
                        assertTrue(checkedTargets.isEmpty())
                        assertTrue(requireNotNull(peerChoice().config[SemanticsActions.OnClick].action).invoke())
                        awaitFrame(decor, "exact peer selected without querying width $width font $font", width = width, height = 480) {
                            peerChoice().config[SemanticsProperties.Selected]
                        }
                        assertTrue(checkedTargets.isEmpty())
                        val checkButton = semanticNodes(root).single { node ->
                            node.config.contains(SemanticsActions.OnClick) &&
                                node.config.getOrNull(SemanticsProperties.Text)?.any { it.text == "Check device" } == true
                        }
                        assertFalse(checkButton.config.contains(SemanticsProperties.Disabled))
                        assertTrue(requireNotNull(checkButton.config[SemanticsActions.OnClick].action).invoke())
                        assertEquals(listOf(peerTarget), checkedTargets)
                        val scroll = semanticNodes(root).single { it.config.contains(SemanticsActions.ScrollBy) }
                        val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                        if (range.maxValue() > 0) assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, range.maxValue()))
                        awaitFrame(decor, "completed view disclaimer reachable width $width font $font", width = width, height = 480) {
                            root.measureAndLayoutForTest()
                            unmergedNodes(root).any { node -> node.config.getOrNull(SemanticsProperties.Text)?.any {
                                it.text == "These results are from the last reported syncs. Files may have changed since then." } == true && node.boundsInRoot.bottom <= 480.5f && node.boundsInRoot.top >= -.5f }
                        }
                        saveImage(captureDirectory, captureName, decor)
                        val runningLabels = listOf("Running when checked", "1 of 2 file transfers and local deletions completed when reported.",
                            "Running status recorded 42s before the report.")
                        fun runningLabel(text: String) = unmergedNodes(root).single { node ->
                            node.config.getOrNull(SemanticsProperties.Text)?.any { it.text == text } == true
                        }
                        val heading = runningLabel(runningLabels.first())
                        assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f,
                            heading.positionInRoot.y - scroll.boundsInRoot.top))
                        awaitFrame(decor, "running sample and age visible width $width font $font", width = width, height = 480) {
                            root.measureAndLayoutForTest()
                            runningLabels.all { label ->
                                val node = runningLabel(label)
                                node.positionInRoot.y >= -.5f && node.positionInRoot.y + node.size.height <= 480.5f
                            }
                        }
                        saveImage(captureDirectory, "native-action-check-${width}dp-font${font.toInt()}.png", decor)
                        if (width == 320 && font == 2f) {
                            val guidance = "Use Check device to request a sync report."
                            val failure = "Comparison unavailable"
                            val staleNote = "These results are from the last reported syncs. Files may have changed since then."
                            shown.value = details.copy(peers = emptyList())
                            awaitFrame(decor, "listed devices before a result", width = width, height = 480) {
                                val labels = dialogTexts(root)
                                guidance in labels && failure !in labels && staleNote !in labels
                            }
                            shown.value = NativeCompletedDetails.Unavailable
                            awaitFrame(decor, "idle without a selectable peer", width = width, height = 480) {
                                val labels = dialogTexts(root)
                                "Refresh devices" in labels && guidance !in labels && failure !in labels && staleNote !in labels
                            }
                            shown.value = details.copy(peers = listOf(running.copy(ageAtPeerSnapshotMs = 0, runningWhenChecked = false, actionCounts = null)))
                            awaitFrame(decor, "checked device returned no comparable report", width = width, height = 480) {
                                val labels = dialogTexts(root)
                                failure in labels && guidance !in labels && staleNote in labels
                            }
                            assertEquals(listOf(peerTarget), checkedTargets)
                        }
                    } finally { controller.pause().stop().destroy() }
                }
            }
        } finally { RuntimeEnvironment.setQualifiers(originalQualifiers) }
    }

    @Test fun expandedBackupsKeepBothAddTargetsSeparateAtNormalText() = inspect(1f, "font-1")
    @Test fun expandedBackupsKeepBothAddTargetsSeparateAtLargeText() = inspect(2f, "font-2")

    @Test @Config(qualifiers = "w900dp-h412dp-land-mdpi")
    fun readOnlyFolderSetupExplainsAccessBeforeModesInLandscape() = inspectReadOnlyLandscape(1f, "font-1")

    @Test @Config(qualifiers = "w900dp-h412dp-land-mdpi")
    fun readOnlyFolderSetupExplainsAccessBeforeModesInLandscapeAtLargeText() = inspectReadOnlyLandscape(2f, "font-2")

    private fun inspectReadOnlyLandscape(fontScale: Float, suffix: String) {
        RuntimeEnvironment.setFontScale(fontScale)
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.all.isEmpty())
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        val folderId = "e".repeat(32)
        val folderName = "Centeral-QA-Pair-${"1".repeat(32)}"
        val provider = installAccountTestProvider(application).apply {
            canWrite = false
            availableResources = syncFixtureResources(application, mapOf(folderId to folderName))
        }
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        assertTrue(ProviderAccess.read(application).allowed)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        var primaryFailure: Throwable? = null
        try {
            val activity = controller.setup().visible().get()
            val decor = activity.window.decorView
            val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java]
            fun awaitLandscape(description: String, ready: () -> Boolean) =
                awaitFrame(decor, description, width = 900, height = 412, ready = ready)
            fun scroll(root: ViewRootForTest): SemanticsNode = semanticNodes(root).single {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                    it.config.contains(SemanticsActions.ScrollBy)
            }
            fun inside(bounds: Rect, viewport: Rect) = bounds.width > 0f && bounds.height > 0f &&
                bounds.left >= viewport.left - .5f && bounds.top >= viewport.top - .5f &&
                bounds.right <= viewport.right + .5f && bounds.bottom <= viewport.bottom + .5f
            fun requireWholeNode(node: SemanticsNode, viewport: Rect) {
                val raw = Rect(node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                assertTrue("Complete node must fit its viewport: $raw within $viewport", inside(raw, viewport))
                assertTrue(inside(node.boundsInRoot, viewport))
            }
            fun toEnd(description: String, root: () -> ViewRootForTest) {
                val initial = scroll(root())
                assertFalse("Pixel scrolling is only for the actual dialog", initial.config.contains(SemanticsActions.ScrollToIndex))
                val range = initial.config[SemanticsProperties.VerticalScrollAxisRange]
                assertTrue(range.maxValue().isFinite() && range.value().isFinite())
                if (range.maxValue() - range.value() > .5f) {
                    assertTrue(requireNotNull(initial.config[SemanticsActions.ScrollBy].action)
                        .invoke(0f, range.maxValue() - range.value()))
                }
                awaitLandscape(description) {
                    val current = root().also { it.measureAndLayoutForTest() }
                    val observed = scroll(current).config[SemanticsProperties.VerticalScrollAxisRange]
                    observed.maxValue().isFinite() && observed.value().isFinite() &&
                        observed.maxValue() - observed.value() <= .5f
                }
            }
            awaitLandscape("one read-only available folder discovered") {
                !owner.state.value.busy && owner.state.value.snapshot.available.singleOrNull()?.let {
                    it.id == folderId && it.canWrite == false
                } == true && roots(decor).size == 1
            }
            assertEquals(900, decor.width)
            assertEquals(412, decor.height)
            assertEquals(fontScale, activity.resources.configuration.fontScale, .001f)
            assertEquals(1f, activity.resources.displayMetrics.density, .001f)
            val saved = prefs.all.toMap()
            val mutations = provider.mutations
            val priorLaunch = shadowOf(activity).peekNextStartedActivity()
            val catalog = scroll(roots(decor).single())
            val availableIndex = catalog.config[SemanticsProperties.IndexForKey].invoke("available:$folderId")
            assertTrue(availableIndex >= 0)
            assertTrue(requireNotNull(catalog.config[SemanticsActions.ScrollToIndex].action).invoke(availableIndex))
            awaitLandscape("resting card exposes discovered read-only access") {
                val nodes = semanticNodes(roots(decor).single())
                nodes.any { it.config.contains(SemanticsProperties.Text) &&
                    it.config[SemanticsProperties.Text].any { text -> text.text == "Folder access: Read only" } } &&
                    clickable(roots(decor).single(), "Set up folder") != null
            }
            // The card now includes access context. Scroll normally to its action if large text needs room.
            val availableRoot = roots(decor).single()
            val availableSetup = requireNotNull(clickable(availableRoot, "Set up folder"))
            val catalogViewport = scroll(availableRoot).boundsInRoot
            val setupBottom = maxOf(availableSetup.positionInRoot.y + availableSetup.size.height,
                availableSetup.touchBoundsInRoot.bottom)
            if (setupBottom > catalogViewport.bottom) {
                assertTrue(requireNotNull(scroll(availableRoot).config[SemanticsActions.ScrollBy].action)
                    .invoke(0f, setupBottom - catalogViewport.bottom + 8f))
            }
            awaitLandscape("exact available folder setup control is visible") {
                val root = roots(decor).single()
                clickable(root, "Set up folder")?.let { node ->
                    val viewport = scroll(root).boundsInRoot
                    val raw = Rect(node.positionInRoot.x, node.positionInRoot.y,
                        node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                    inside(raw, viewport) && inside(node.touchBoundsInRoot, viewport)
                } == true
            }
            val setup = requireNotNull(clickable(roots(decor).single(), "Set up folder"))
            requireWholeNode(setup, scroll(roots(decor).single()).boundsInRoot)
            assertTrue(requireNotNull(setup.config[SemanticsActions.OnClick].action).invoke())
            awaitLandscape("actual read-only setup dialog") {
                ownedAvailableDialogRoots(activity).singleOrNull()?.let { dialog ->
                    dialog.measureAndLayoutForTest()
                    dialogTexts(dialog).contains(folderName)
                } == true
            }
            val dialog = ownedAvailableDialogRoots(activity).single()
            val dialogLocation = IntArray(2).also(dialog.view::getLocationOnScreen)
            val hostLocation = IntArray(2).also(decor::getLocationOnScreen)
            assertValidVisible(Rect((dialogLocation[0] - hostLocation[0]).toFloat(),
                (dialogLocation[1] - hostLocation[1]).toFloat(),
                (dialogLocation[0] - hostLocation[0] + dialog.view.width).toFloat(),
                (dialogLocation[1] - hostLocation[1] + dialog.view.height).toFloat()), decor.width, decor.height)
            val viewport = scroll(dialog).boundsInRoot
            assertEquals(0f, scroll(dialog).config[SemanticsProperties.VerticalScrollAxisRange].value(), .5f)
            fun textNode(label: String): SemanticsNode = semanticNodes(dialog).single { node ->
                node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { it.text == label }
            }
            fun modeNode(mode: SyncMode): SemanticsNode = requireNotNull(
                path(dialog.semanticsOwner.rootSemanticsNode, mode.label),
            ).last()
            val reasonText = "This account currently has read-only access."
            val reason = textNode(reasonText)
            requireWholeNode(reason, viewport)
            val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
            assertTrue(requireNotNull(reason.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single()
            assertEquals(reasonText, layout.layoutInput.text.text)
            assertTrue("The explanation must have actual text lines", layout.lineCount > 0)
            assertEquals("The visible final line must include the complete explanation", reasonText.length,
                layout.getLineEnd(layout.lineCount - 1, visibleEnd = true))
            for (line in 0 until layout.lineCount) {
                assertFalse(layout.isLineEllipsized(line))
                assertTrue(layout.getLineLeft(line) >= -.5f && layout.getLineRight(line) <= reason.size.width + .5f)
                assertTrue(reason.positionInRoot.y + layout.getLineTop(line) >= viewport.top - .5f)
                assertTrue(reason.positionInRoot.y + layout.getLineBottom(line) <= viewport.bottom + .5f)
            }
            val orderedModes = listOf(SyncMode.ReceiveOnly, SyncMode.SendReceive, SyncMode.SendOnly).map(::modeNode)
            val firstMode = orderedModes.first()
            assertTrue("Explain the restriction before the allowed choice",
                reason.positionInRoot.y + reason.size.height <= firstMode.positionInRoot.y + .5f)
            orderedModes.zipWithNext().forEach { (before, after) ->
                assertTrue("Read-only setup puts Receive only before the unchanged unavailable choices",
                    before.positionInRoot.y + before.size.height <= after.positionInRoot.y + .5f)
            }
            if (fontScale == 1f) {
                requireWholeNode(firstMode, viewport)
                assertTrue("The allowed mode is initially reachable at normal text", inside(firstMode.touchBoundsInRoot, viewport))
            }
            // This checks mode state/permission semantics, not physical reachability or activation.
            for (mode in SyncMode.entries) {
                val node = modeNode(mode)
                assertEquals(Role.RadioButton, node.config[SemanticsProperties.Role])
                assertEquals(mode.publishes, node.config.contains(SemanticsProperties.Disabled))
                assertEquals(mode == SyncMode.ReceiveOnly, node.config[SemanticsProperties.Selected])
            }
            fun fixedActions(root: ViewRootForTest): List<Rect> {
                val body = scroll(root)
                val dialogBounds = Rect(0f, 0f, root.view.width.toFloat(), root.view.height.toFloat())
                return listOf("Choose local folder", "Cancel").map { label ->
                    val node = requireNotNull(clickable(root, label))
                    assertTrue("$label is outside the scrolling content",
                        generateSequence(node.parent) { it.parent }.none { it.id == body.id })
                    requireWholeNode(node, dialogBounds)
                    assertTrue(inside(node.touchBoundsInRoot, dialogBounds))
                    assertTrue(node.touchBoundsInRoot.width >= 48f && node.touchBoundsInRoot.height >= 48f)
                    assertTrue(node.touchBoundsInRoot.top >= body.boundsInRoot.bottom - .5f)
                    node.boundsInRoot
                }.also { bounds -> assertFalse("Setup actions do not overlap", intersects(bounds[0], bounds[1])) }
            }
            val initialActions = fixedActions(dialog)
            saveImage(captureDirectory, "read-only-setup-landscape-$suffix.png", dialog.view)
            // Enlarged text may need body scrolling, but the entire allowed mode must remain reachable.
            val receiveBeforeScroll = modeNode(SyncMode.ReceiveOnly)
            val receiveRaw = Rect(receiveBeforeScroll.positionInRoot.x, receiveBeforeScroll.positionInRoot.y,
                receiveBeforeScroll.positionInRoot.x + receiveBeforeScroll.size.width,
                receiveBeforeScroll.positionInRoot.y + receiveBeforeScroll.size.height)
            if (!inside(receiveRaw, viewport) || !inside(receiveBeforeScroll.touchBoundsInRoot, viewport)) {
                assertTrue(requireNotNull(scroll(dialog).config[SemanticsActions.ScrollBy].action)
                    .invoke(0f, receiveBeforeScroll.positionInRoot.y - viewport.top))
                awaitLandscape("the complete allowed mode is reachable without moving the footer") {
                    dialog.measureAndLayoutForTest()
                    val receive = modeNode(SyncMode.ReceiveOnly)
                    val raw = Rect(receive.positionInRoot.x, receive.positionInRoot.y,
                        receive.positionInRoot.x + receive.size.width, receive.positionInRoot.y + receive.size.height)
                    inside(raw, viewport) && inside(receive.touchBoundsInRoot, viewport)
                }
            }
            val receive = modeNode(SyncMode.ReceiveOnly)
            requireWholeNode(receive, viewport)
            assertTrue(inside(receive.touchBoundsInRoot, viewport))
            assertTrue(receive.touchBoundsInRoot.width >= 48f && receive.touchBoundsInRoot.height >= 48f)
            assertEquals(initialActions, fixedActions(dialog))
            toEnd("read-only folder details remain reachable") { ownedAvailableDialogRoots(activity).single() }
            val finalDialog = ownedAvailableDialogRoots(activity).single()
            assertEquals("The action row does not move with content", initialActions, fixedActions(finalDialog))
            val cancel = requireNotNull(clickable(finalDialog, "Cancel"))
            assertTrue(requireNotNull(cancel.config[SemanticsActions.OnClick].action).invoke())
            awaitLandscape("ordinary cancellation closes the setup dialog") {
                ownedAvailableDialogRoots(activity).isEmpty()
            }
            assertSame(priorLaunch, shadowOf(activity).peekNextStartedActivity())
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
            assertEquals(saved, prefs.all)
            assertEquals("Setup inspection and cancellation must not mutate Provider state; " +
                "foreground=${owner.state.value}\n${provider.mutationDiagnostics()}", mutations, provider.mutations)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (cleanupFailure: Throwable) {
                primaryFailure?.addSuppressed(cleanupFailure) ?: throw cleanupFailure
            }
        }
    }

    @Test
    @Config(qualifiers = "w900dp-h480dp-land-mdpi")
    @OptIn(androidx.compose.foundation.layout.ExperimentalLayoutApi::class)
    fun embeddedFolderAdmissionKeepsRefreshBoundsAndFocusStable() {
        for ((fontScale, suffix) in listOf(1f to "font-1", 2f to "font-2")) {
            val canChoose = androidx.compose.runtime.mutableStateOf(false)
            val refreshing = androidx.compose.runtime.mutableStateOf(false)
            val contributed = androidx.compose.runtime.mutableStateOf(false)
            val toolbarWidth = androidx.compose.runtime.mutableStateOf(900f)
            var refreshCalls = 0
            var addCalls = 0
            val controller = Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
            val choreographerWasPaused = ShadowChoreographer.isPaused()
            val choreographerFrameDelay = ShadowChoreographer.getFrameDelay()
            var primaryFailure: Throwable? = null
            try {
                ShadowChoreographer.setPaused(true)
                ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
                val activity = controller.setup().get()
                activity.setContent {
                    androidx.compose.runtime.CompositionLocalProvider(
                        androidx.compose.ui.platform.LocalDensity provides androidx.compose.ui.unit.Density(1f, fontScale),
                    ) {
                        com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme {
                          val tabs = androidx.compose.runtime.remember {
                            androidx.compose.runtime.movableContentOf {
                              androidx.compose.foundation.layout.FlowRow(
                                horizontalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(8.dp),
                              ) {
                                listOf("Folder sync", "Send files", "App folders").forEach { label ->
                                  androidx.compose.material3.TextButton(onClick = {},
                                    modifier = androidx.compose.ui.Modifier.heightIn(min = 48.dp).semantics {
                                      role = Role.Tab; selected = label == "Folder sync"
                                    }) { androidx.compose.material3.Text(label) }
                                }
                              }
                            }
                          }
                          androidx.compose.foundation.layout.Column(androidx.compose.ui.Modifier.width(toolbarWidth.value.dp).fillMaxHeight()) {
                            if (!contributed.value) tabs()
                            SyncWorkspaceLayout(
                                embedded = true,
                                refreshing = refreshing.value,
                                refreshEnabled = !refreshing.value,
                                canChooseFolder = canChoose.value,
                                secondaryAdd = canChoose.value,
                                onRefresh = { refreshCalls++ },
                                onAdd = { addCalls++ },
                                onFabHeight = { error("Embedded toolbar must not mount the standalone FAB") },
                                leadingControls = if (contributed.value) tabs else null,
                            ) { androidx.compose.material3.Text("Owned folder toolbar fixture", modifier = androidx.compose.ui.Modifier.fillMaxSize()) }
                          }
                        }
                    }
                }
                controller.visible()
                val decor = activity.window.decorView
                fun node(label: String): SemanticsNode? = roots(decor).singleOrNull()?.let {
                    path(it.semanticsOwner.rootSemanticsNode, label)?.last()
                }
                fun folderViewport(): SemanticsNode = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode,
                    "Owned folder toolbar fixture", clickableOnly = false)?.last())
                fun awaitToolbarFrame(description: String, ready: () -> Boolean) =
                    awaitFrame(decor, description, width = 900, height = 480, ready = ready)
                awaitToolbarFrame("disabled Add and enabled Refresh in embedded toolbar") {
                    node("Add folder")?.config?.contains(SemanticsProperties.Disabled) == true &&
                        node("Refresh and sync")?.config?.contains(SemanticsProperties.Disabled) == false
                }
                val baselineContent = folderViewport().boundsInRoot
                saveImage(captureDirectory, "embedded-toolbar-baseline-$suffix.png", decor)
                contributed.value = true
                awaitToolbarFrame("contributed tabs and complete folder controls") {
                    val tabs = listOf("Folder sync", "Send files", "App folders").map { requireNotNull(node(it)) }
                    val refresh = requireNotNull(node("Refresh and sync"))
                    if (fontScale == 1f) tabs.all { kotlin.math.abs(it.boundsInRoot.center.y - refresh.boundsInRoot.center.y) < 1f }
                    else tabs.maxOf { it.boundsInRoot.bottom } <= refresh.boundsInRoot.top
                }
                val contributedContent = folderViewport().boundsInRoot
                if (fontScale == 1f) {
                    assertTrue("Same-width/font inline layout must increase the real folder viewport", contributedContent.height > baselineContent.height)
                    assertTrue(contributedContent.top < baselineContent.top)
                } else {
                    assertEquals("Large text retains the stacked viewport", baselineContent, contributedContent)
                }
                println("Owned embedded toolbar $suffix baselineTop=${baselineContent.top} baselineHeight=${baselineContent.height} " +
                    "contributedTop=${contributedContent.top} contributedHeight=${contributedContent.height}")
                fun assertCompleteControls() {
                    val labels = listOf("Folder sync", "Send files", "App folders", "Refresh and sync", "Add folder")
                    val all = buildList<SemanticsNode> {
                        fun visit(item: SemanticsNode) { add(item); item.children.forEach(::visit) }
                        visit(roots(decor).single().semanticsOwner.rootSemanticsNode)
                    }
                    labels.forEach { label -> assertEquals("One $label control", 1, all.count { item ->
                        item.config.contains(SemanticsActions.OnClick) && item.config.contains(SemanticsProperties.Text) &&
                            item.config[SemanticsProperties.Text].any { it.text == label }
                    }) }
                    val controls = labels.map { requireNotNull(node(it)) }
                    controls.forEachIndexed { index, control ->
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(control.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val text = layouts.single()
                        assertEquals(labels[index], text.layoutInput.text.text)
                        assertEquals(labels[index].length, text.getLineEnd(text.lineCount - 1))
                        repeat(text.lineCount) { assertFalse(text.isLineEllipsized(it)) }
                        assertValidVisible(control.touchBoundsInRoot, toolbarWidth.value.toInt(), decor.height)
                        assertTrue(control.touchBoundsInRoot.width >= 48f && control.touchBoundsInRoot.height >= 48f)
                    }
                    for (left in controls.indices) for (right in left + 1 until controls.size) {
                        assertFalse("Toolbar targets must not overlap", intersects(controls[left].touchBoundsInRoot, controls[right].touchBoundsInRoot))
                    }
                    listOf("Folder sync", "Send files", "App folders").forEach { label ->
                        assertEquals(label == "Folder sync", requireNotNull(node(label)).config[SemanticsProperties.Selected])
                    }
                }
                assertCompleteControls()
                val initialRefresh = requireNotNull(node("Refresh and sync"))
                val initialAdd = requireNotNull(node("Add folder"))
                val refreshBounds = initialRefresh.boundsInRoot
                val addBounds = initialAdd.boundsInRoot
                val refreshTouch = initialRefresh.touchBoundsInRoot
                val addTouch = initialAdd.touchBoundsInRoot
                for (bounds in listOf(refreshBounds, addBounds, refreshTouch, addTouch)) {
                    assertValidVisible(bounds, decor.width, decor.height)
                }
                assertFalse("The two toolbar hit targets must remain distinct", intersects(refreshTouch, addTouch))
                val root = roots(decor).single()
                // Deliver the normal focus event after the Compose root is mounted.
                controller.windowFocusChanged(true)
                awaitToolbarFrame("owned embedded toolbar window receives focus") {
                    root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                        .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                }
                val inputMode = org.robolectric.util.ReflectionHelpers
                    .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                assertTrue(inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                awaitToolbarFrame("embedded toolbar enters keyboard input mode") {
                    inputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard
                }
                assertTrue(requireNotNull(initialRefresh.config[SemanticsActions.RequestFocus].action).invoke())
                awaitToolbarFrame("Refresh owns keyboard focus before admission changes") {
                    node("Refresh and sync")?.let(::isFocused) == true
                }
                toolbarWidth.value = 360f
                awaitToolbarFrame("narrow fallback keeps the same focused Refresh") {
                    val refresh = requireNotNull(node("Refresh and sync"))
                    refresh.id == initialRefresh.id && isFocused(refresh) &&
                        listOf("Folder sync", "Send files", "App folders").maxOf { requireNotNull(node(it)).boundsInRoot.bottom } <= refresh.boundsInRoot.top
                }
                assertCompleteControls()
                saveImage(captureDirectory, "embedded-toolbar-narrow-$suffix.png", decor)
                toolbarWidth.value = 900f
                awaitToolbarFrame("wide layout restores geometry without replacing Refresh") {
                    node("Refresh and sync")?.let { it.id == initialRefresh.id && isFocused(it) && it.boundsInRoot == refreshBounds } == true
                }
                saveImage(captureDirectory, "embedded-toolbar-unavailable-$suffix.png", decor)
                canChoose.value = true
                awaitToolbarFrame("Add becomes enabled without replacing or moving Refresh") {
                    node("Add folder")?.config?.contains(SemanticsProperties.Disabled) == false &&
                        node("Refresh and sync")?.let(::isFocused) == true
                }
                val admittedRefresh = requireNotNull(node("Refresh and sync"))
                val admittedAdd = requireNotNull(node("Add folder"))
                assertEquals(initialRefresh.id, admittedRefresh.id)
                assertEquals(initialAdd.id, admittedAdd.id)
                assertEquals(refreshBounds, admittedRefresh.boundsInRoot)
                assertEquals(addBounds, admittedAdd.boundsInRoot)
                assertEquals(refreshTouch, admittedRefresh.touchBoundsInRoot)
                assertEquals(addTouch, admittedAdd.touchBoundsInRoot)
                saveImage(captureDirectory, "embedded-toolbar-ready-$suffix.png", decor)
                fun pressEnter() {
                    var keyFailure: Throwable? = null
                    try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN,
                        android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { keyFailure = failure; throw failure }
                    finally {
                        try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP,
                            android.view.KeyEvent.KEYCODE_ENTER))) }
                        catch (failure: Throwable) { keyFailure?.addSuppressed(failure) ?: throw failure }
                    }
                }
                // Ordinary Enter must still target the originally focused Refresh.
                pressEnter()
                awaitToolbarFrame("Refresh action after admission transition") { refreshCalls == 1 }
                assertEquals(0, addCalls)
                assertTrue(requireNotNull(admittedAdd.config[SemanticsActions.RequestFocus].action).invoke())
                awaitToolbarFrame("Add owns keyboard focus only after explicit selection") {
                    node("Add folder")?.let(::isFocused) == true
                }
                pressEnter()
                awaitToolbarFrame("explicit Add action is preserved") { addCalls == 1 }
                canChoose.value = false
                refreshing.value = true
                awaitToolbarFrame("busy toolbar disables both existing controls") {
                    node("Add folder")?.config?.contains(SemanticsProperties.Disabled) == true &&
                        node("Refresh and sync")?.config?.contains(SemanticsProperties.Disabled) == true
                }
                assertEquals(refreshBounds, requireNotNull(node("Refresh and sync")).boundsInRoot)
                assertEquals(addBounds, requireNotNull(node("Add folder")).boundsInRoot)
                assertEquals(1, refreshCalls)
                assertEquals(1, addCalls)
                assertNull(shadowOf(activity).peekNextStartedActivity())
            } catch (failure: Throwable) {
                primaryFailure = failure
                throw failure
            } finally {
                var cleanupFailure: Throwable? = null
                try { controller.pause().stop().destroy() }
                catch (failure: Throwable) { cleanupFailure = failure }
                try { ShadowChoreographer.setFrameDelay(choreographerFrameDelay) }
                catch (failure: Throwable) { cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure }
                try { ShadowChoreographer.setPaused(choreographerWasPaused) }
                catch (failure: Throwable) { cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure }
                cleanupFailure?.let { primaryFailure?.addSuppressed(it) ?: throw it }
            }
        }
    }

    @Test fun accountHintWaitsForDiscoveryAndRetainsKnownMismatch() {
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue("The Activity fixture must start with isolated preferences", prefs.all.isEmpty())
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        val saved = JSONArray().put(JSONObject().put("id", "c".repeat(32))
            .put("name", "Saved account fixture").put("tree_uri", "content://test.documents/tree/root")
            .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", TEST_SYNC_ACCOUNT)).toString()
        assertTrue(prefs.edit().putString("sets", saved).commit())
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val hookEnteredAt = java.util.concurrent.atomic.AtomicLong()
        val testThread = Thread.currentThread()
        val hookThreadInfo = java.util.concurrent.atomic.AtomicReference<String?>()
        val gateTimeoutStack = java.util.concurrent.atomic.AtomicReference<String?>()
        var refreshStartedAt = 0L
        var refreshReturnedAt = 0L
        var framePhase = "not-started"
        var framePhaseAt = 0L
        val frameMaxMs = linkedMapOf<String, Long>()
        fun traceFramePhase(next: String) {
            val now = System.nanoTime()
            if (framePhaseAt != 0L) {
                val elapsedMs = TimeUnit.NANOSECONDS.toMillis(now - framePhaseAt)
                frameMaxMs[framePhase] = maxOf(frameMaxMs[framePhase] ?: 0L, elapsedMs)
            }
            framePhase = next
            framePhaseAt = if (next == "complete" || next == "failed") 0L else now
        }
        val provider = installAccountTestProvider(application).apply { account = null }
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        assertTrue(ProviderAccess.read(application).allowed)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        val choreographerWasPaused = ShadowChoreographer.isPaused()
        val choreographerFrameDelay = ShadowChoreographer.getFrameDelay()
        var primaryFailure: Throwable? = null
        try {
            // Advance animation frames only through this fixture's bounded frame pump.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val setupStartedAt = System.nanoTime()
            val activity = controller.setup().visible().get()
            val setupElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - setupStartedAt)
            val decor = activity.window.decorView
            val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java]
            fun texts(): List<String> = roots(decor).flatMap(::semanticNodes)
                .filter { it.config.contains(SemanticsProperties.Text) }
                .flatMap { it.config[SemanticsProperties.Text] }.map { it.text }
            val hint = "Switch to this folder's account and retry discovery before syncing."
            fun discoveryDiagnostics(): String {
                val state = owner.state.value
                val enteredAt = hookEnteredAt.get()
                val hookAgeMs = if (enteredAt == 0L) null else
                    TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - enteredAt)
                return "gate_entered=${entered.count == 0L}; release_count=${release.count}; " +
                    "setup_ms=$setupElapsedMs; hook_age_ms=$hookAgeMs; busy=${state.busy}; " +
                    "account=${state.snapshot.accountId}; saved_set_present=${state.snapshot.sets.any { it.name == "Saved account fixture" }}; " +
                    "root_count=${roots(decor).size}; texts=${texts()}; errors=${state.snapshot.errors}; " +
                    "hook_thread=${hookThreadInfo.get()}; refresh_started_ns=$refreshStartedAt; " +
                    "refresh_returned_ns=$refreshReturnedAt; refresh_returned=${refreshReturnedAt != 0L}; " +
                    "refresh_ms=${if (refreshStartedAt == 0L) null else TimeUnit.NANOSECONDS.toMillis((refreshReturnedAt.takeIf { it != 0L } ?: System.nanoTime()) - refreshStartedAt)}; " +
                    "frame_phase=$framePhase; frame_max_ms=$frameMaxMs; gate_timeout_test_stack=${gateTimeoutStack.get()}"
            }
            // Settle cold Activity setup before starting the bounded discovery hold.
            // A failed initial discovery keeps the published account unknown for the retry.
            awaitFrame(decor, "settled signed-out discovery and mounted retained folder",
                diagnostics = ::discoveryDiagnostics, tracePhase = ::traceFramePhase) {
                val state = owner.state.value
                !state.busy && state.snapshot.accountId == null &&
                    "Centeral is not signed in" in state.snapshot.errors &&
                    "Saved account fixture" in texts() &&
                    roots(decor).any { clickable(it, "Refresh and sync") != null }
            }
            assertEquals(1L, entered.count)
            assertTrue(provider.scopedAccounts.isEmpty())
            val refresh = roots(decor).mapNotNull { clickable(it, "Refresh and sync") }.single()
            provider.account = TEST_OTHER_ACCOUNT
            provider.beforeScoped = {
                hookEnteredAt.set(System.nanoTime())
                hookThreadInfo.set("${Thread.currentThread().name}; is_main=${Looper.myLooper() == Looper.getMainLooper()}")
                entered.countDown()
                val released = release.await(20, TimeUnit.SECONDS)
                if (!released) gateTimeoutStack.set(testThread.stackTrace.take(24).joinToString("\n"))
                check(released) { "Discovery fixture was not released" }
            }
            refreshStartedAt = System.nanoTime()
            val refreshAccepted = requireNotNull(refresh.config[SemanticsActions.OnClick].action).invoke()
            refreshReturnedAt = System.nanoTime()
            assertTrue(refreshAccepted)
            awaitFrame(decor, "retained folder while discovery is actually suspended",
                diagnostics = ::discoveryDiagnostics, tracePhase = ::traceFramePhase) {
                entered.count == 0L && owner.state.value.busy && owner.state.value.snapshot.accountId == null &&
                    "Saved account fixture" in texts() && "Updating folder sync…" in texts() &&
                    roots(decor).any {
                        path(it.semanticsOwner.rootSemanticsNode, "Sync now")?.last()
                            ?.config?.contains(SemanticsProperties.Disabled) == true
                    }
            }
            assertFalse("An unknown account must not be described as the wrong account", hint in texts())
            assertFalse(roots(decor).any { clickable(it, "Sync now") != null })
            release.countDown()
            awaitFrame(decor, "known different account and its retained switch guidance",
                diagnostics = ::discoveryDiagnostics, tracePhase = ::traceFramePhase) {
                !owner.state.value.busy && owner.state.value.snapshot.accountId == TEST_OTHER_ACCOUNT && hint in texts()
            }
            assertEquals(TEST_OTHER_ACCOUNT, provider.account)
            assertFalse(roots(decor).any { clickable(it, "Sync now") != null })
            assertEquals(saved, prefs.getString("sets", null))
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            release.countDown()
            var cleanupFailure: Throwable? = null
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync")
                    .result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (failure: Throwable) {
                cleanupFailure = failure
            }
            try { ShadowChoreographer.setFrameDelay(choreographerFrameDelay) }
            catch (failure: Throwable) {
                cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
            }
            try { ShadowChoreographer.setPaused(choreographerWasPaused) }
            catch (failure: Throwable) {
                cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
            }
            cleanupFailure?.let { failure ->
                val primary = primaryFailure
                if (primary != null) primary.addSuppressed(failure) else throw failure
            }
        }
    }


    @Test
    @Config(shadows = [DialogRootInsetsShadow::class])
    fun newSpaceActiveEditingRestoresFocusAndSelectionAfterRecreation() = withNewSpaceDraft { fixture ->
        val text = "Rotation keeps this draft"
        fixture.editName(text)
        assertTrue(requireNotNull(fixture.nameNode().config[SemanticsActions.SetSelection].action)
            .invoke(3, 11, false))
        fixture.awaitDialog("selected Name text before recreation") {
            fixture.nameNode().config[SemanticsProperties.TextSelectionRange] == TextRange(3, 11) &&
                isFocused(fixture.nameNode())
        }
        fixture.modelIme(true)
        assertTrue(requireNotNull(ViewCompat.getRootWindowInsets(fixture.dialog().view))
            .isVisible(WindowInsetsCompat.Type.ime()))

        fixture.rotate()
        fixture.awaitDialog("same-account active editing restored on the new Activity") {
            fixture.owner().state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                !fixture.owner().state.value.busy &&
                nameText(fixture.nameNode()) == text && isFocused(fixture.nameNode()) &&
                fixture.nameNode().config[SemanticsProperties.TextSelectionRange] == TextRange(3, 11)
        }
        assertEquals(TextRange(3, 11), fixture.nameNode().config[SemanticsProperties.TextSelectionRange])
        assertFalse(fixture.nameNode().config.contains(SemanticsProperties.Disabled))
    }

    @Test
    @Config(shadows = [DialogRootInsetsShadow::class])
    fun newSpaceFreshAndHiddenKeyboardDraftsDoNotRequestKeyboardAfterRecreation() = withNewSpaceDraft { fixture ->
        assertEquals("", nameText(fixture.nameNode()))
        assertFalse(isFocused(fixture.nameNode()))
        assertFalse(fixture.nameNode().config.contains(SemanticsProperties.Disabled))
        fixture.modelIme(false)
        fixture.hideKeyboard()
        fixture.rotate()
        fixture.awaitDialog("fresh draft remains mounted without Name focus") {
            fixture.owner().state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                !fixture.owner().state.value.busy &&
                nameText(fixture.nameNode()).isEmpty() && !isFocused(fixture.nameNode())
        }
        assertFalse(fixture.keyboardVisible())

        val text = "Keyboard deliberately hidden"
        fixture.editName(text)
        fixture.modelIme(false)
        fixture.hideKeyboard()
        assertTrue(isFocused(fixture.nameNode()))
        assertFalse(requireNotNull(ViewCompat.getRootWindowInsets(fixture.dialog().view))
            .isVisible(WindowInsetsCompat.Type.ime()))
        assertFalse(fixture.keyboardVisible())
        fixture.rotate()
        fixture.awaitDialog("hidden-keyboard draft is retained on the new Activity") {
            fixture.owner().state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                nameText(fixture.nameNode()) == text &&
                !fixture.nameNode().config.contains(SemanticsProperties.Disabled) &&
                !fixture.owner().state.value.busy
        }
        assertFalse("A deliberately hidden keyboard must not receive a new show request",
            fixture.keyboardVisible())
    }

    @Test
    @Config(shadows = [DialogRootInsetsShadow::class])
    fun newSpaceDeliberateViewportFocusIsNotStolenAfterRecreation() = withNewSpaceDraft { fixture ->
        val text = "Focus intentionally moved"
        fixture.editName(text)
        fixture.modelIme(true)
        assertTrue(requireNotNull(fixture.viewportNode().config[SemanticsActions.RequestFocus].action).invoke())
        fixture.awaitDialog("the actual dialog viewport owns focus") {
            isFocused(fixture.viewportNode()) && !isFocused(fixture.nameNode())
        }
        assertTrue(requireNotNull(ViewCompat.getRootWindowInsets(fixture.dialog().view))
            .isVisible(WindowInsetsCompat.Type.ime()))
        fixture.rotate()
        fixture.awaitDialog("blurred draft remains mounted without Name focus") {
            fixture.owner().state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                !fixture.owner().state.value.busy &&
                nameText(fixture.nameNode()) == text && !isFocused(fixture.nameNode()) &&
                !fixture.nameNode().config.contains(SemanticsProperties.Disabled)
        }
    }

    @Test
    @Config(shadows = [DialogRootInsetsShadow::class])
    fun newSpaceKnownChangedAccountDraftStaysDisabledAfterRecreation() = withNewSpaceDraft { fixture ->
        val text = "Original account draft"
        fixture.editName(text)
        fixture.modelIme(true)
        fixture.provider.account = TEST_OTHER_ACCOUNT
        val unscopedBefore = fixture.provider.unscopedRequests
        val mutationsBefore = fixture.provider.mutations
        assertTrue(fixture.owner().submit(SyncForegroundAction.RefreshAndSync))
        fixture.awaitDialog("stale-account refresh rejects before discovering a replacement") {
            val state = fixture.owner().state.value
            !state.busy && state.snapshot.accountId == null &&
                state.snapshot.errors.contains(
                    "The Centeral account changed. Return to the intended account and retry.") &&
                fixture.nameNode().config.contains(SemanticsProperties.Disabled) &&
                nameText(fixture.nameNode()) == text
        }
        assertEquals("A stale refresh must not discover the replacement account", unscopedBefore,
            fixture.provider.unscopedRequests)
        assertEquals("A stale refresh must not mutate Provider state", mutationsBefore,
            fixture.provider.mutations)
        // A separate user refresh may discover the new owner; the rejected action cannot rebind itself.
        assertTrue(fixture.owner().submit(SyncForegroundAction.RefreshAndSync))
        fixture.awaitDialog("known other account disables the original account's draft") {
            fixture.owner().state.value.snapshot.accountId == TEST_OTHER_ACCOUNT &&
                !fixture.owner().state.value.busy &&
                fixture.nameNode().config.contains(SemanticsProperties.Disabled) &&
                dialogTexts(fixture.dialog()).contains(
                    "The current account changed or is unavailable. Close this dialog and retry discovery before choosing a folder.")
        }
        fixture.hideKeyboard()
        fixture.rotate()
        fixture.awaitDialog("disabled-account draft remains disabled on the new Activity") {
            fixture.owner().state.value.snapshot.accountId == TEST_OTHER_ACCOUNT &&
                !fixture.owner().state.value.busy &&
                nameText(fixture.nameNode()) == text &&
                fixture.nameNode().config.contains(SemanticsProperties.Disabled) &&
                !isFocused(fixture.nameNode())
        }
        assertFalse(fixture.keyboardVisible())
    }

    // Robolectric models IME requests but not root-window IME insets. Model only
    // the owned dialog's ViewRootImpl; leave the View/ViewGroup shadow hierarchy intact.
    @org.robolectric.annotation.Implements(className = "android.view.ViewRootImpl", isInAndroidSdk = false)
    class DialogRootInsetsShadow : org.robolectric.shadows.ShadowViewRootImpl() {
        @org.robolectric.annotation.RealObject
        private lateinit var ownedRoot: Any

        companion object {
            private val modeled = java.util.IdentityHashMap<Any, android.view.WindowInsets>()
            fun model(view: View, insets: android.view.WindowInsets): Any {
                val root = requireNotNull(org.robolectric.util.ReflectionHelpers
                    .callInstanceMethod<Any?>(view, "getViewRootImpl"))
                synchronized(modeled) {
                    check(!modeled.containsKey(root)) { "Dialog root insets already modeled" }
                    modeled[root] = insets
                }
                return root
            }
            fun remove(root: Any) = synchronized(modeled) { modeled.remove(root) }
        }

        @org.robolectric.annotation.Implementation(minSdk = 35)
        protected fun getWindowInsets(forceConstruct: Boolean): android.view.WindowInsets? =
            synchronized(modeled) { modeled[ownedRoot] }
                ?: org.robolectric.shadow.api.Shadow.directlyOn<android.view.WindowInsets?>(
                    ownedRoot, "android.view.ViewRootImpl", "getWindowInsets",
                    org.robolectric.util.ReflectionHelpers.ClassParameter.from(
                        java.lang.Boolean.TYPE, forceConstruct))
    }

    private inner class NewSpaceFixture(
        val controller: org.robolectric.android.controller.ActivityController<MainActivity>,
        val provider: AccountTestProvider,
    ) {
        private val modeledRoots = mutableListOf<Any>()
        private val repository = SyncRepository(RuntimeEnvironment.getApplication())
        fun activity(): MainActivity = controller.get()
        fun owner(): SyncForegroundOwner = ViewModelProvider(activity(),
            SyncForegroundOwner.Factory(activity().applicationContext))[SyncForegroundOwner::class.java]

        fun dialog(): ViewRootForTest = requireNotNull(ownedDialogRoots(activity()).singleOrNull()) {
            "Exactly one current-Activity New sync space dialog must be mounted"
        }
        fun nameNode(): SemanticsNode = unmergedNodes(dialog()).filter {
            it.config.contains(SemanticsProperties.EditableText)
        }.single()
        fun viewportNode(): SemanticsNode {
            var current = nameNode().parent
            val candidates = mutableListOf<SemanticsNode>()
            while (current != null) {
                val node = current
                if (node.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                    node.config.contains(SemanticsActions.ScrollBy) &&
                    node.config.contains(SemanticsActions.RequestFocus) &&
                    node.config.contains(SemanticsProperties.Focused) &&
                    !node.config.contains(SemanticsProperties.EditableText)) candidates += node
                current = node.parent
            }
            return candidates.single()
        }
        fun awaitDialog(description: String, ready: () -> Boolean) {
            awaitFrame(activity().window.decorView, description, diagnostics = {
                "owned_dialog_count=${ownedDialogRoots(activity()).size}; " +
                    "account=${owner().state.value.snapshot.accountId}; busy=${owner().state.value.busy}; " +
                    "repository_busy=${repository.busy.value}"
            }) {
                val candidates = ownedDialogRoots(activity())
                if (candidates.size != 1) return@awaitFrame false
                val root = candidates.single()
                root.measureAndLayoutForTest()
                if (!dialogTexts(root).contains("Name (optional)")) return@awaitFrame false
                ready()
            }
        }
        fun editName(text: String) {
            // Window-focus delivery pumps frames after the initial enabled-field check.
            // The real periodic worker can reserve the shared repository in that interval,
            // temporarily disabling Name even after foreground discovery has finished.
            awaitDialog("current-account Name is ready for editing after window focus") {
                val state = owner().state.value
                state.snapshot.accountId == TEST_SYNC_ACCOUNT && !state.busy && !repository.busy.value &&
                    dialog().view.hasWindowFocus() &&
                    !nameNode().config.contains(SemanticsProperties.Disabled)
            }
            assertFalse(nameNode().config.contains(SemanticsProperties.Disabled))
            assertTrue(requireNotNull(nameNode().config[SemanticsActions.RequestFocus].action).invoke())
            assertTrue(requireNotNull(nameNode().config[SemanticsActions.SetText].action)
                .invoke(AnnotatedString(text)))
            awaitDialog("edited Name owns actual Compose focus") {
                nameText(nameNode()) == text && isFocused(nameNode())
            }
        }
        fun modelIme(visible: Boolean) {
            val view = dialog().view
            assertTrue(view.isAttachedToWindow)
            assertTrue(view.isShown)
            val realInsets = requireNotNull(view.rootWindowInsets) {
                "The owned dialog must have actual root-window insets before modeling IME visibility"
            }
            val ime = android.view.WindowInsets.Type.ime()
            val modeled = android.view.WindowInsets.Builder(realInsets)
                .setInsets(ime, if (visible) android.graphics.Insets.of(0, 0, 0, 180) else android.graphics.Insets.NONE)
                .setVisible(ime, visible).build()
            modeledRoots += DialogRootInsetsShadow.model(view, modeled)
            assertEquals(visible, requireNotNull(ViewCompat.getRootWindowInsets(view)).isVisible(WindowInsetsCompat.Type.ime()))
        }
        fun hideKeyboard() {
            val view = dialog().view
            val input = activity().getSystemService(android.view.inputmethod.InputMethodManager::class.java)
            assertTrue(input.hideSoftInputFromWindow(view.windowToken, 0))
            assertFalse(shadowOf(input).isSoftInputVisible)
        }
        fun keyboardVisible(): Boolean = shadowOf(activity()
            .getSystemService(android.view.inputmethod.InputMethodManager::class.java)).isSoftInputVisible

        fun rotate() {
            val previous = activity()
            val configuration = Configuration(previous.resources.configuration).apply {
                orientation = if (orientation == Configuration.ORIENTATION_LANDSCAPE)
                    Configuration.ORIENTATION_PORTRAIT else Configuration.ORIENTATION_LANDSCAPE
            }
            controller.configurationChange(configuration)
            assertNotSame("The test must recreate the Activity", previous, activity())
            controller.visible()
            awaitDialog("the recreated Activity owns its restored dialog") { true }
            assertTrue("The recreated Activity decor must be attached",
                activity().window.decorView.isAttachedToWindow)
            focusDialogWindow()
        }
        fun focusDialogWindow() {
            // Deliver the normal window-focus notification to this one owned dialog.
            val view = dialog().view
            val rootObject = org.robolectric.util.ReflectionHelpers
                .callInstanceMethod<Any>(view, "getViewRootImpl")
            val rootShadow = org.robolectric.shadow.api.Shadow
                .extract<org.robolectric.shadows.ShadowViewRootImpl>(rootObject)
            rootShadow.callWindowFocusChanged(true)
            awaitDialog("the owned dialog receives its queued window-focus notification") {
                dialog().view === view && view.hasWindowFocus()
            }
            assertTrue(view.hasWindowFocus())
        }
        fun removeInsetModels() {
            modeledRoots.forEach { DialogRootInsetsShadow.remove(it) }
            modeledRoots.clear()
        }
    }

    private fun withNewSpaceDraft(body: (NewSpaceFixture) -> Unit) {
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue("The recreation fixture must start with isolated preferences", prefs.all.isEmpty())
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        val provider = installAccountTestProvider(application)
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        assertTrue(ProviderAccess.read(application).allowed)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        val fixture = NewSpaceFixture(controller, provider)
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        var primaryFailure: Throwable? = null
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            var bootstrapDetails = "accountMatches=unobserved; busy=unobserved; " +
                "errorCount=unobserved; FABcount=unobserved"
            awaitFrame(activity.window.decorView, "known-account empty state and Add folder",
                diagnostics = {
                    "attached=${activity.window.decorView.isAttachedToWindow}; lastObserved=($bootstrapDetails)"
                }) {
                val state = fixture.owner().state.value
                val ready = !state.busy && state.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                    state.snapshot.errors.isEmpty() &&
                    roots(activity.window.decorView).any { folderFab(it) != null }
                bootstrapDetails = "accountMatches=${state.snapshot.accountId == TEST_SYNC_ACCOUNT}; " +
                    "busy=${state.busy}; errorCount=${state.snapshot.errors.size}; " +
                    "FABcount=${roots(activity.window.decorView).count { folderFab(it) != null }}"
                ready
            }
            val fab = roots(activity.window.decorView).mapNotNull(::folderFab).single()
            assertTrue(requireNotNull(fab.config[SemanticsActions.OnClick].action).invoke())
            fixture.awaitDialog("actual new-space dialog with enabled Name") {
                !fixture.nameNode().config.contains(SemanticsProperties.Disabled) &&
                    nameText(fixture.nameNode()).isEmpty()
            }
            fixture.focusDialogWindow()
            body(fixture)
            assertTrue(fixture.owner().state.value.snapshot.sets.isEmpty())
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            fun cleanup(action: () -> Unit) {
                try { action() } catch (failure: Throwable) {
                    cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
                }
            }
            cleanup { controller.pause().stop().destroy() }
            cleanup { WorkManager.getInstance(application).cancelUniqueWork("centeralsync")
                .result.get(5, TimeUnit.SECONDS) }
            cleanup { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) }
            cleanup { fixture.removeInsetModels() }
            cleanup { ShadowChoreographer.setFrameDelay(frameDelay) }
            cleanup { ShadowChoreographer.setPaused(wasPaused) }
            cleanupFailure?.let { failure ->
                val primary = primaryFailure
                if (primary != null) primary.addSuppressed(failure) else throw failure
            }
        }
    }

    private fun ownedDialogRoots(activity: MainActivity): List<ViewRootForTest> =
        android.view.inspector.WindowInspector.getGlobalWindowViews()
            .filter { it.isAttachedToWindow && it.isShown && contextOwns(it.context, activity) }
            .flatMap(::roots).filter { root -> dialogTexts(root).contains("New sync space") }

    private fun ownedAvailableDialogRoots(activity: MainActivity): List<ViewRootForTest> =
        android.view.inspector.WindowInspector.getGlobalWindowViews()
            .filter { it.isAttachedToWindow && it.isShown && contextOwns(it.context, activity) }
            .flatMap(::roots).filter { root ->
                val texts = dialogTexts(root)
                texts.contains("Set up folder") && texts.contains("Choose local folder")
            }

    private fun contextOwns(context: Context, activity: MainActivity): Boolean {
        var current = context
        val visited = java.util.Collections.newSetFromMap(java.util.IdentityHashMap<Context, Boolean>())
        while (visited.add(current)) {
            if (current === activity) return true
            if (current !is android.content.ContextWrapper) return false
            current = current.baseContext
        }
        return false
    }

    private fun unmergedNodes(root: ViewRootForTest): List<SemanticsNode> = buildList {
        fun visit(node: SemanticsNode) {
            add(node)
            node.children.forEach(::visit)
        }
        visit(root.semanticsOwner.unmergedRootSemanticsNode)
    }

    private fun dialogTexts(root: ViewRootForTest): List<String> = unmergedNodes(root)
        .filter { it.config.contains(SemanticsProperties.Text) }
        .flatMap { it.config[SemanticsProperties.Text] }.map { it.text }

    private fun nameText(node: SemanticsNode): String = node.config[SemanticsProperties.EditableText].text

    private fun isFocused(node: SemanticsNode): Boolean =
        node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]


    @Test fun folderReviewKeyboardFocusSurvivesOrReturnsToTheToggle() {
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.all.isEmpty())
        val names = listOf("Healthy folder", "First review folder", "Focused review folder")
        val ids = listOf("a".repeat(32), "b".repeat(32), "c".repeat(32))
        val rows = JSONArray(names.mapIndexed { index, name ->
            JSONObject().put("id", ids[index]).put("name", name)
                .put("tree_uri", "content://test.documents/tree/${ids[index]}")
                .put("group_ids", JSONArray()).put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
        })
        fun issue(index: Int) = FolderSyncIssue(ids[index], "remote_unavailable", names[index], "Retry when available.")
        fun saveIssues(vararg indexes: Int) {
            val edit = prefs.edit()
            if (indexes.isEmpty()) edit.remove(FOLDER_SYNC_NOTICE_KEY)
            else edit.putString(FOLDER_SYNC_NOTICE_KEY, FolderSyncNotice(null, indexes.map(::issue)).json())
            assertTrue(edit.commit())
        }
        assertTrue(prefs.edit().putString("sets", rows.toString()).commit())
        saveIssues(1, 2)
        installAccountTestProvider(application)
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            name = "TestCenteralProvider"
            packageName = ProviderAccess.PACKAGE
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        var primaryFailure: Throwable? = null
        try {
            val activity = controller.setup().visible().get()
            val decor = activity.window.decorView
            fun tree() = roots(decor).singleOrNull()?.semanticsOwner?.rootSemanticsNode
            fun node(label: String, action: Boolean = true) = tree()?.let { path(it, label, action)?.last() }
            fun details(name: String): SemanticsNode? = tree()?.let { root ->
                path(root, name, false)?.asReversed()?.firstNotNullOfOrNull { path(it, "Details & sharing")?.last() }
            }
            fun settle(label: String, ready: () -> Boolean) = awaitFrame(decor, label, width = 520, height = 1120, ready = ready)
            fun focus(node: SemanticsNode) = assertTrue(requireNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
            fun enter() {
                val down = activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))
                val up = activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))
                assertTrue(down && up)
            }
            val review = "Show folders needing review"
            val all = "Show all folders"
            settle("all attached folders before filtering") { node(review) != null && node(names[0], false) != null }
            val root = roots(decor).single()
            controller.windowFocusChanged(true)
            settle("owned workspace window receives focus") {
                root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                    .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
            }
            val inputMode = org.robolectric.util.ReflectionHelpers
                .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
            assertTrue(inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
            settle("owned workspace enters keyboard mode") { inputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard }
            focus(requireNotNull(node(review)))
            settle("review toggle owns keyboard focus") { node(review)?.let(::isFocused) == true }
            enter()
            settle("review list shows only the two affected rows") {
                node(all)?.let(::isFocused) == true && node(names[0], false) == null &&
                    node(names[1], false) != null && node(names[2], false) != null
            }
            val surviving = requireNotNull(details(names[2]))
            focus(surviving)
            settle("second review folder owns focus") { details(names[2])?.let(::isFocused) == true }
            saveIssues(2)
            settle("resolving another folder preserves the same focused action") {
                node(names[1], false) == null && details(names[2])?.let { it.id == surviving.id && isFocused(it) } == true
            }
            assertValidVisible(requireNotNull(details(names[2])).boundsInRoot, decor.width, decor.height)
            saveImage(captureDirectory, "folder-review-surviving-keyboard-focus.png", decor)
            saveIssues()
            settle("resolving the focused row returns focus to the toggle") {
                node(names[2], false) == null && node("No folders need review.", false) != null && node(all)?.let(::isFocused) == true
            }
            assertValidVisible(requireNotNull(node(all)).boundsInRoot, decor.width, decor.height)
            saveImage(captureDirectory, "folder-review-empty-keyboard-focus.png", decor)
            enter()
            settle("Enter on the fallback restores the complete list") {
                node(review)?.let(::isFocused) == true && node(names[0], false) != null
            }
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (failure: Throwable) { primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun localDetachmentFeedbackNamesFolderWithoutHidingExistingError() {
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.all.isEmpty())
        val id = "e".repeat(32)
        val name = "Research notes"
        val warning = "Earlier recovery still needs attention. " +
            (1..12).joinToString(" ") { "Retained recovery detail $it." }
        val saved = JSONObject().put("id", id).put("name", name)
            .put("tree_uri", "content://test.documents/tree/root")
            .put("group_ids", JSONArray()).put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
        assertTrue(prefs.edit().putString("sets", JSONArray().put(saved).toString()).commit())
        installAccountTestProvider(application)
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            this.name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        var primaryFailure: Throwable? = null
        try {
            val activity = controller.setup().visible().get()
            val decor = activity.window.decorView
            val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java]
            awaitFrame(decor, "local folder ready before removal") {
                !owner.state.value.busy && owner.state.value.snapshot.accountId == TEST_SYNC_ACCOUNT
            }
            // This unrelated warning is not settled by local removal or rediscovery.
            assertTrue(prefs.edit().putString(PICKER_ERROR_KEY, warning).commit())
            fun feedbackPath(): List<SemanticsNode>? = roots(decor).singleOrNull()?.let { root ->
                path(root.semanticsOwner.rootSemanticsNode, warning, false)
            }
            fun feedbackScroll(): SemanticsNode? = feedbackPath()?.lastOrNull {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
            }
            awaitFrame(decor, "long existing warning has an independent scroll region") {
                feedbackScroll()?.config?.get(SemanticsProperties.VerticalScrollAxisRange)?.maxValue()?.let { it > 0f } == true
            }
            val priorFeedback = requireNotNull(feedbackScroll())
            val priorRange = priorFeedback.config[SemanticsProperties.VerticalScrollAxisRange]
            assertTrue(requireNotNull(priorFeedback.config[SemanticsActions.ScrollBy].action).invoke(0f, priorRange.maxValue()))
            awaitFrame(decor, "existing feedback is scrolled to its end before Remove") {
                feedbackScroll()?.config?.get(SemanticsProperties.VerticalScrollAxisRange)?.let {
                    it.maxValue() > 0f && it.value() >= it.maxValue() - .5f
                } == true
            }
            assertTrue(owner.submit(SyncForegroundAction.Remove(owner.state.value.snapshot.sets.single { it.id == id })))
            val label = "Detached local folder: $name"
            awaitFrame(decor, "named local detachment alongside existing warning") {
                !owner.state.value.busy && owner.state.value.snapshot.detachedFolder?.id == id &&
                    roots(decor).singleOrNull()?.let { root ->
                        val text = semanticNodes(root).filter { it.config.contains(SemanticsProperties.Text) }
                            .flatMap { it.config[SemanticsProperties.Text] }.map { it.text }
                        label in text && warning in text
                    } == true
            }
            val root = roots(decor).single()
            for (text in listOf(label, warning)) {
                val chain = requireNotNull(path(root.semanticsOwner.rootSemanticsNode, text, false))
                assertTrue(chain.any { it.config.contains(SemanticsProperties.LiveRegion) &&
                    it.config[SemanticsProperties.LiveRegion] == androidx.compose.ui.semantics.LiveRegionMode.Polite })
                val node = chain.last()
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertFalse(layout.didOverflowHeight)
                assertFalse(layout.multiParagraph.didExceedMaxLines)
                assertEquals(text.length, layout.getLineEnd(layout.lineCount - 1))
                for (line in 0 until layout.lineCount) {
                    assertFalse(layout.isLineEllipsized(line))
                    assertTrue(layout.getLineLeft(line) >= -.5f && layout.getLineRight(line) <= node.size.width + .5f)
                }
                // The new confirmation is entirely visible. The long retained error deliberately
                // remains scrollable, with its opening visible beside the confirmation.
                assertValidVisible(node.boundsInRoot, decor.width, decor.height)
                if (text == label) assertTrue(node.boundsInRoot.height + .5f >= node.size.height)
            }
            val currentRange = requireNotNull(feedbackScroll()).config[SemanticsProperties.VerticalScrollAxisRange]
            assertEquals(0f, currentRange.value(), .5f)
            assertTrue("The full retained warning is still reachable", currentRange.maxValue() > 0f)
            assertTrue(SyncRepository(application).sets().isEmpty())
            assertEquals(warning, prefs.getString(PICKER_ERROR_KEY, null))
            saveImage(captureDirectory, "folder-detached-local-compact.png", decor)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (failure: Throwable) { primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun savedFolderLocalResultFollowsStatusAndKeepsKeyboardActionsReachable() {
        val originalQualifiers = RuntimeEnvironment.getQualifiers()
        val splitPreservesInitialActions = mutableListOf<Boolean>()
        try {
            for (dark in listOf(false, true)) for (scale in listOf(1f, 2f)) {
                val theme = if (dark) "dark" else "light"
                RuntimeEnvironment.setQualifiers("w320dp-h480dp-${if (dark) "night" else "notnight"}-mdpi")
                val controller = Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
                try {
                    val activity = controller.setup().visible().get()
                    val decor = activity.window.decorView
                    val date = 123456789L
                    val set = SyncSet("d".repeat(32), "Shared research and reference archive",
                        "content://test.documents/tree/root", emptySet(), lastSyncMs = date,
                        accountId = TEST_SYNC_ACCOUNT, mode = SyncMode.ReceiveOnly,
                        lastConflictCount = 2, lastConflictMs = date)
                    val saved = androidx.compose.runtime.mutableStateOf(set)
                    val account = androidx.compose.runtime.mutableStateOf(TEST_SYNC_ACCOUNT)
                    val live = androidx.compose.runtime.mutableStateOf<SyncFolderActivity?>(null)
                    val noChanges = SyncLocalResultView.Recorded(SyncLocalResult(date, 0, 0, 0,
                        SyncMode.ReceiveOnly, "fixture-provider"))
                    val longer = SyncLocalResultView.Recorded(SyncLocalResult(date, 2, 1, 0,
                        SyncMode.SendReceive, "fixture-provider"))
                    val result = androidx.compose.runtime.mutableStateOf<SyncLocalResultView>(noChanges)
                    val actions = mutableListOf<String>()
                    activity.setContent {
                        androidx.compose.runtime.CompositionLocalProvider(
                            androidx.compose.ui.platform.LocalDensity provides androidx.compose.ui.unit.Density(1f, scale),
                        ) {
                            com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme {
                                androidx.compose.material3.Surface {
                                    androidx.compose.foundation.layout.Column(androidx.compose.ui.Modifier.fillMaxSize()
                                        .verticalScroll(androidx.compose.foundation.rememberScrollState())) {
                                        SyncSetCard(saved.value, live.value != null, account.value, emptyList(), true,
                                            result.value, live.value, onRefreshSharing = {}, onSync = { actions += "sync" },
                                            onConfirmAccount = { actions += "confirm" }, onRemove = { actions += "remove" },
                                            onModeChange = { false }, onEnabledChange = { enabled ->
                                                actions += if (enabled) "resume" else "pause"
                                                saved.value = saved.value.copy(enabled = enabled)
                                                true
                                            }, onReviewSharing = { _, _ -> })
                                    }
                                }
                            }
                        }
                    }
                    fun root() = roots(decor).single()
                    fun route(label: String, action: Boolean) = path(root().semanticsOwner.rootSemanticsNode, label, action)
                    fun node(label: String, action: Boolean = false) = requireNotNull(route(label, action)).last()
                    fun layout(node: SemanticsNode) = Rect(node.positionInRoot.x, node.positionInRoot.y,
                        node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                    fun contains(viewport: Rect, bounds: Rect) = bounds.width > 0f && bounds.height > 0f &&
                        bounds.left >= viewport.left - .5f && bounds.right <= viewport.right + .5f &&
                        bounds.top >= viewport.top - .5f && bounds.bottom <= viewport.bottom + .5f
                    fun viewport(route: List<SemanticsNode>) = route.last {
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                    }
                    fun fullAction(node: SemanticsNode, view: Rect): Boolean =
                        contains(view, layout(node)) && contains(view, node.touchBoundsInRoot) &&
                            node.touchBoundsInRoot.height >= 48f && node.touchBoundsInRoot.width >= 48f
                    fun reveal(label: String, action: Boolean = false): SemanticsNode {
                        repeat(6) {
                            val route = requireNotNull(route(label, action))
                            val target = route.last()
                            val scroller = viewport(route)
                            val view = scroller.boundsInRoot
                            if (if (action) fullAction(target, view) else contains(view, layout(target))) return target
                            val bounds = if (action && target.touchBoundsInRoot.height > 0f) target.touchBoundsInRoot else layout(target)
                            val delta = if (bounds.top < view.top) bounds.top - view.top - 8f else bounds.bottom - view.bottom + 8f
                            val range = scroller.config[SemanticsProperties.VerticalScrollAxisRange]
                            val destination = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                            assertTrue(requireNotNull(scroller.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                            awaitFrame(decor, "settled visibility of $label") {
                                val current = requireNotNull(route(label, action))
                                val currentScroller = viewport(current)
                                val seen = current.last()
                                (if (action) fullAction(seen, currentScroller.boundsInRoot)
                                    else contains(currentScroller.boundsInRoot, layout(seen))) ||
                                    kotlin.math.abs(currentScroller.config[SemanticsProperties.VerticalScrollAxisRange].value() - destination) <= .5f
                            }
                        }
                        error("Saved folder label is not fully visible: $label")
                    }
                    val locale = activity.resources.configuration.locales[0]
                    val observedDate = java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                        java.text.DateFormat.SHORT, locale).format(java.util.Date(date))
                    val timestamp = "Last local sync: $observedDate"
                    val noChangesText = "No changes in the last sync."
                    val longerText = "2 outgoing changes · 1 incoming change\nRecorded in send and receive mode."
                    val longerFullText = "Last sync on this device: $observedDate\n$longerText"
                    awaitFrame(decor, "saved state, exact timestamp and no-change result") {
                        roots(decor).size == 1 && route(timestamp, false) != null && route(noChangesText, false) != null
                    }
                    controller.windowFocusChanged(true)
                    val input = org.robolectric.util.ReflectionHelpers
                        .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root(), "getInputModeManager")
                    assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                    awaitFrame(decor, "owned saved folder window accepts keyboard") {
                        root().view.hasWindowFocus() && input.inputMode == androidx.compose.ui.input.InputMode.Keyboard
                    }
                    fun layoutText(label: String) {
                        val target = reveal(label)
                        val results = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(target.config[SemanticsActions.GetTextLayoutResult].action).invoke(results))
                        val text = results.single()
                        assertEquals(scale, text.layoutInput.density.fontScale, .001f)
                        assertEquals(label, text.layoutInput.text.text)
                        assertEquals(label.length, text.getLineEnd(text.lineCount - 1))
                        val lineBounds = (0 until text.lineCount).map { line ->
                            Rect(text.getLineLeft(line), text.getLineTop(line), text.getLineRight(line), text.getLineBottom(line))
                        }
                        val paragraph = text.multiParagraph
                        println("Saved result text $theme font${scale.toInt()}: size=${text.size} renderedNode=${target.size} " +
                            "layout=${layout(target)} constraints=${text.layoutInput.constraints} paragraph=${paragraph.width}x${paragraph.height} " +
                            "overflowWidth=${text.didOverflowWidth} overflowHeight=${text.didOverflowHeight} " +
                            "maxLinesExceeded=${paragraph.didExceedMaxLines} lines=$lineBounds " +
                            "composeInput=${text.javaClass.protectionDomain.codeSource?.location}")
                        // The paragraph may retain maxWidth after the arranged node shrinks to its lines.
                        // Check the actual line geometry and visible node, including any truncation.
                        assertFalse("Saved result does not exceed its line limit", paragraph.didExceedMaxLines)
                        assertEquals("Saved result text layout matches the arranged node", target.size, text.size)
                        val textArea = Rect(0f, 0f, target.size.width.toFloat(), target.size.height.toFloat())
                        lineBounds.forEachIndexed { line, bounds ->
                            assertFalse("Saved result line $line is not ellipsized", text.isLineEllipsized(line))
                            assertTrue("Saved result line $line stays within its text node: $bounds in $textArea",
                                contains(textArea, bounds))
                        }
                    }
                    fun observeSplit(label: String) {
                        val stateBounds = layout(node("Automatic sync enabled"))
                        val direction = layout(node("Receive only"))
                        val time = layout(node(timestamp))
                        val local = layout(node(label))
                        val sync = layout(node("Sync now", true))
                        val pause = layout(node("Pause", true))
                        val view = viewport(requireNotNull(route(timestamp, false))).boundsInRoot
                        val timeFullyVisible = contains(view, time)
                        val syncFullyVisible = fullAction(node("Sync now", true), view)
                        val pauseFullyVisible = fullAction(node("Pause", true), view)
                        val timestampCount = semanticNodes(root()).count { candidate ->
                            candidate.config.contains(SemanticsProperties.Text) &&
                                candidate.config[SemanticsProperties.Text].any { it.text == timestamp }
                        }
                        assertEquals("The saved local timestamp appears once", 1, timestampCount)
                        assertNull(route("Last sync on this device: $observedDate\n$label", false))
                        println("Saved result $theme font${scale.toInt()}: state=$stateBounds mode=$direction " +
                            "time=$time result=$local sync=$sync pause=$pause viewport=$view timeFullyVisible=$timeFullyVisible " +
                            "syncFullyVisible=$syncFullyVisible pauseFullyVisible=$pauseFullyVisible")
                        splitPreservesInitialActions += time.top >= maxOf(stateBounds.bottom, direction.bottom) - .5f &&
                            time.bottom <= minOf(sync.top, pause.top) + .5f && local.top >= maxOf(sync.bottom, pause.bottom) - .5f &&
                            timeFullyVisible && syncFullyVisible && pauseFullyVisible
                    }
                    observeSplit(noChangesText)
                    val stableAnchor = layout(node(set.name)).top
                    saveImage(captureDirectory, "folder-result-$theme-font${scale.toInt()}-no-change.png", decor)
                    result.value = longer
                    awaitFrame(decor, "recorded counts and historical mode") { route(longerText, false) != null }
                    observeSplit(longerText)
                    assertEquals(stableAnchor, layout(node(set.name)).top, .5f)
                    saveImage(captureDirectory, "folder-result-$theme-font${scale.toInt()}-recorded-mode.png", decor)
                    layoutText(timestamp)
                    layoutText(longerText)
                    fun key(code: Int) {
                        val down = activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, code))
                        val up = activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, code))
                        if (code == android.view.KeyEvent.KEYCODE_ENTER) assertTrue(down && up)
                    }
                    val sync = reveal("Sync now", action = true)
                    assertTrue(requireNotNull(sync.config[SemanticsActions.RequestFocus].action).invoke())
                    awaitFrame(decor, "Sync now focused and visible") {
                        val route = requireNotNull(route("Sync now", true))
                        route.last().id == sync.id && isFocused(route.last()) && fullAction(route.last(), viewport(route).boundsInRoot)
                    }
                    key(android.view.KeyEvent.KEYCODE_ENTER)
                    key(android.view.KeyEvent.KEYCODE_TAB)
                    fun assertFocused(label: String, id: Int) {
                        awaitFrame(decor, "$label retains exact fully visible keyboard target") {
                            val route = requireNotNull(route(label, true))
                            val target = route.last()
                            target.id == id && isFocused(target) && fullAction(target, viewport(route).boundsInRoot)
                        }
                    }
                    val pauseId = node("Pause", true).id
                    assertFocused("Pause", pauseId)
                    key(android.view.KeyEvent.KEYCODE_ENTER)
                    assertFocused("Resume", pauseId)
                    assertFalse(saved.value.enabled)
                    assertTrue(node("Sync now").config.contains(SemanticsProperties.Disabled))
                    key(android.view.KeyEvent.KEYCODE_ENTER)
                    assertFocused("Pause", pauseId)
                    assertEquals(set, saved.value)
                    assertEquals(listOf("sync", "pause", "resume"), actions)
                    assertEquals(longer, result.value)
                    val unavailable = "Last sync activity: $observedDate\nSaved sync result unavailable"
                    result.value = SyncLocalResultView.Unavailable
                    awaitFrame(decor, "unavailable previous local result stays explicit") { route(unavailable, false) != null }
                    assertNull(route(timestamp, false))
                    assertTrue(layout(node("Sync now", true)).bottom <= layout(node(unavailable)).top + .5f)
                    layoutText(unavailable)
                    result.value = longer
                    live.value = SyncFolderActivity("fixture-session", set, "fixture-provider", null,
                        SyncLocalProgress(SyncLocalPhase.Downloading, 0, 1))
                    awaitFrame(decor, "active result remains secondary to actual local progress") { route("Syncing on this device", false) != null }
                    assertTrue(layout(node("Syncing on this device")).bottom <= layout(node("Sync now")).top + .5f)
                    assertNull(route(timestamp, false))
                    assertTrue(layout(node("Sync now")).bottom <= layout(node(longerFullText)).top + .5f)
                    live.value = null
                    account.value = "e".repeat(64)
                    awaitFrame(decor, "foreign-account recovery remains before disabled action") { route("Another account", false) != null }
                    assertTrue(layout(node("Another account")).bottom <= layout(node("Sync now")).top + .5f)
                    assertNull(route(timestamp, false))
                    assertTrue(layout(node("Sync now")).bottom <= layout(node(longerFullText)).top + .5f)
                    assertEquals(listOf("sync", "pause", "resume"), actions)
                } finally { controller.pause().stop().destroy() }
            }
        } finally { RuntimeEnvironment.setQualifiers(originalQualifiers) }
        assertTrue("The complete timestamp precedes both visible 48dp actions and detail follows: $splitPreservesInitialActions",
            splitPreservesInitialActions.size == 8 && splitPreservesInitialActions.all { it })
    }

    @Test fun folderPauseResumeKeepsCompactLongNameControlsAndPersistsThroughActualOwner() {
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.all.isEmpty())
        val name = "Shared research notes and reference material retained on this device"
        val saved = JSONObject().put("id", "d".repeat(32)).put("name", name)
            .put("tree_uri", "content://test.documents/tree/root")
            .put("group_ids", JSONArray()).put("last_sync_ms", 123456789L)
            .put("last_conflict_count", 2).put("last_conflict_ms", 123456789L)
            .put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
        val resultKey = LOCAL_RESULT_PREFIX + saved.getString("id")
        val recorded = JSONObject().put("version", 1).put("set_id", saved.getString("id"))
            .put("account_id", TEST_SYNC_ACCOUNT).put("tree_authority", "test.documents").put("tree_document_id", "root")
            .put("completed_at_ms", 123456789L).put("outgoing_changes", 2).put("incoming_changes", 1)
            .put("conflicts", 2).put("mode", "send_receive").put("provider_generation", "historical-owner").toString()
        val cleanupError = "Owned cleanup remains unresolved"
        assertTrue(prefs.edit().putString("sets", JSONArray().put(saved).toString())
            .putString(resultKey, recorded).putString("last_error", cleanupError).commit())
        val provider = installAccountTestProvider(application)
        val resourceIds = syncResourceKinds(saved.getString("id")).keys.toList()
        fun sharedGroup(id: String, label: String, resourceCount: Int?): JSONObject =
            JSONObject().put("id", id).put("name", label).put("members", JSONArray().put(
                JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin")))
                .apply { resourceCount?.let { count -> put("resources", JSONArray().apply {
                    resourceIds.take(count).forEach { resource -> put(JSONObject()
                        .put("app_id", CenteralClient.APP_ID).put("resource_id", resource)) }
                }) } }
        provider.groups = JSONArray()
            .put(sharedGroup("group-family", "Family research and documents group", 3))
            .put(sharedGroup("group-project", "Project collaborators for extended archive", 3))
            .put(sharedGroup("group-zeta", "Zeta", 3))
            .put(sharedGroup("group-partial", "Partial access must not be named as shared", 1))
            .put(sharedGroup("group-unknown", "Unknown access must not be named as shared", null))
        val sharingSummary = "Shared with 3 groups; sharing needs attention; other access unavailable\n" +
            "Groups: Family research and docu…, Project collaborators fo… · +1 more"
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            this.name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        val baselineFontScale = application.resources.configuration.fontScale
        val choreographerWasPaused = ShadowChoreographer.isPaused()
        val choreographerFrameDelay = ShadowChoreographer.getFrameDelay()
        var primaryFailure: Throwable? = null
        try {
            var activity = controller.setup().visible().get()
            var decor = activity.window.decorView
            val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java]
            awaitFrame(decor, "paused folder discovery") {
                !owner.state.value.busy && owner.state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                    roots(decor).any { clickable(it, "Resume") != null }
            }
            val composeRoot = roots(decor).single()
            val inputMode = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                composeRoot, "getInputModeManager")
            val priorInputMode = inputMode.inputMode
            val keyboardAccepted = inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard)
            println("Owned folder keyboard setup: prior=$priorInputMode accepted=$keyboardAccepted current=${inputMode.inputMode} " +
                "viewFocus=${composeRoot.view.hasFocus()} windowFocus=${composeRoot.view.hasWindowFocus()}")
            assertTrue("Owned folder must accept keyboard input mode", keyboardAccepted)
            awaitFrame(decor, "keyboard input mode") {
                inputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard
            }
            val initial = SyncRepository(application).sets().single()
            assertFalse(initial.enabled)
            assertTrue(roots(decor).flatMap(::semanticNodes).any { node ->
                node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { it.text == name }
            })
            val mutations = provider.mutations
            val minimumTouchHeight = 48f * activity.resources.displayMetrics.density
            fun inside(rect: Rect, viewport: Rect) = rect.width > 0f && rect.height > 0f &&
                rect.left >= viewport.left - 0.5f && rect.top >= viewport.top - 0.5f &&
                rect.right <= viewport.right + 0.5f && rect.bottom <= viewport.bottom + 0.5f
            fun reveal(label: String, action: Boolean = true): SemanticsNode {
                val observations = mutableListOf<String>()
                var frameCount = 0
                fun observe(phase: String, targetPath: List<SemanticsNode>) {
                    val sample = runCatching {
                        val target = targetPath.last()
                        val scrolling = targetPath.asReversed().first {
                            it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                        }
                        val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                        "$phase frames=$frameCount targetId=${target.id},scrollId=${scrolling.id}," +
                            "visual=${target.boundsInRoot},touch=${target.touchBoundsInRoot}," +
                            "position=${target.positionInRoot},size=${target.size},viewport=${scrolling.boundsInRoot}," +
                            "scroll=${range.value()}/${range.maxValue()},reverse=${range.reverseScrolling}"
                    }.getOrElse { "observation failed: ${it.javaClass.name}" }
                    if (observations.size < 12) observations += sample else observations[11] = sample
                }
                repeat(20) { attempt ->
                    val root = roots(decor).single()
                    val targetPath = requireNotNull(path(root.semanticsOwner.rootSemanticsNode, label, action))
                    val target = targetPath.last()
                    val scroll = targetPath.asReversed().first {
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                            it.config.contains(SemanticsActions.ScrollBy)
                    }
                    val viewport = scroll.boundsInRoot
                    val visual = target.boundsInRoot
                    val touch = target.touchBoundsInRoot
                    if (visual.height + 0.5f >= target.size.height.toFloat() &&
                        visual.width + 0.5f >= target.size.width.toFloat() &&
                        inside(visual, viewport) && inside(touch, viewport) && (!action || touch.height >= minimumTouchHeight)) {
                        return target
                    }
                    val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                    val before = range.value()
                    // Fully clipped semantic bounds are zero, not an above-viewport target.
                    val layoutTop = target.positionInRoot.y
                    val layoutBottom = layoutTop + target.size.height
                    val delta = when {
                        layoutTop < viewport.top -> -120f
                        layoutBottom > viewport.bottom -> 120f
                        touch.width > 0f && touch.height > 0f && touch.top < viewport.top -> -120f
                        else -> 120f
                    }
                    observe("before attempt=$attempt label=$label delta=$delta", targetPath)
                    assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    try {
                        awaitFrame(decor, "folder action scroll settling") {
                            val currentPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, label, action))
                            val current = currentPath.asReversed().first {
                                it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                            }
                            val actual = current.config[SemanticsProperties.VerticalScrollAxisRange]
                            frameCount++
                            observe("settling attempt=$attempt label=$label", currentPath)
                            val position = actual.value()
                            if (delta < 0f) position < before - 0.5f || position <= 0f
                            else position > before + 0.5f || position >= actual.maxValue()
                        }
                    } catch (failure: Throwable) {
                        try {
                            println("Owned folder action diagnostic: label=$label attempt=$attempt frames=$frameCount " +
                                "density=${activity.resources.displayMetrics.density},decor=${decor.width}x${decor.height}; " +
                                observations.joinToString("; "))
                            if (captureDirectory != null) {
                                check(decor.width in 1..320 && decor.height in 1..480)
                                saveImage(captureDirectory, "folder-action-scroll-failure.png", decor)
                            }
                        } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                        throw failure
                    }
                }
                val failure = IllegalStateException("Folder action was not fully visible after bounded scrolling: $label")
                try {
                    val finalPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, label, action))
                    observe("exhausted label=$label", finalPath)
                    println("Owned folder action exhausted: label=$label attempts=20 frames=$frameCount " +
                        "font=${activity.resources.configuration.fontScale},choreographerPaused=${ShadowChoreographer.isPaused()}," +
                        "density=${activity.resources.displayMetrics.density},decor=${decor.width}x${decor.height}; " +
                        observations.joinToString("; "))
                    if (captureDirectory != null) {
                        check(decor.width in 1..320 && decor.height in 1..480)
                        saveImage(captureDirectory, "folder-action-scroll-failure.png", decor)
                    }
                } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                throw failure
            }
            fun textNodes(label: String) = roots(decor).flatMap(::semanticNodes).filter { node ->
                node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == label }
            }
            fun assertRestingMetadata(stateLabel: String) {
                fun fullBounds(node: SemanticsNode) = Rect(node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                fun textLayout(node: SemanticsNode): androidx.compose.ui.text.TextLayoutResult {
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    return layouts.single()
                }
                val locationLabel = "Folder: root (test.documents)"
                val location = reveal(locationLabel, action = false)
                val locationLayout = textLayout(location)
                assertEquals("Full location remains in semantics", locationLabel, locationLayout.layoutInput.text.text)
                assertEquals(1, locationLayout.layoutInput.maxLines)
                assertEquals(1, locationLayout.lineCount)
                assertEquals(androidx.compose.ui.text.style.TextOverflow.Ellipsis, locationLayout.layoutInput.overflow)
                assertTrue("Single-line location fits its measured node", locationLayout.getLineBottom(0) <= location.size.height + .5f)
                // Each label is separately revealed through the existing scroll path, without changing focus.
                // This is widget geometry, not a new claim of ordinary keyboard navigation.
                for (label in listOf(stateLabel, initial.mode.label)) {
                    val node = reveal(label, action = false)
                    val layout = textLayout(node)
                    val targetPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, label, false))
                    val viewport = targetPath.asReversed().first {
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                    }.boundsInRoot
                    assertTrue("Complete resting metadata is visible: $label", inside(fullBounds(node), viewport))
                    assertFalse(layout.multiParagraph.didExceedMaxLines)
                    assertFalse(layout.didOverflowHeight)
                    assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                    for (line in 0 until layout.lineCount) assertFalse(layout.isLineEllipsized(line))
                }
                val state = fullBounds(textNodes(stateLabel).single())
                val mode = fullBounds(textNodes(initial.mode.label).single())
                val density = activity.resources.displayMetrics.density
                val sameRow = kotlin.math.abs(state.top - mode.top) <= .5f
                println("Resting folder metadata font=${activity.resources.configuration.fontScale}: " +
                    "state=$state mode=$mode sameRow=$sameRow locationEllipsized=${locationLayout.isLineEllipsized(0)}")
                assertTrue("Labels share a separated row or wrap in reading order: state=$state mode=$mode",
                    if (sameRow) mode.left >= state.right + 12f * density - .5f
                    else mode.top >= state.bottom + 2f * density - .5f)
            }
            assertRestingMetadata("Paused on this device")
            assertTrue(textNodes("Paused on this device").isNotEmpty())
            assertEquals("Collapsed summary retains the distinguishing location", 1,
                textNodes("Folder: root (test.documents)").size)
            assertTrue(textNodes("Your linked devices can access this folder.").isNotEmpty())
            val locale = activity.resources.configuration.locales[0]
            val time = java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                java.text.DateFormat.SHORT, locale).format(java.util.Date(123456789L))
            assertEquals(1, textNodes("Last local sync: $time").size)
            val resultSummary = "2 outgoing changes · 1 incoming change"
            val resultExplanation = "Counts include removals; other devices may still need to sync."
            assertEquals(1, textNodes(resultSummary).size)
            assertTrue(textNodes(resultExplanation).isEmpty())
            assertTrue(textNodes("Last conflict resolution: $time\n2 conflicts resolved automatically.").isNotEmpty())
            assertTrue("A historical result must not hide current cleanup errors", textNodes(cleanupError).isNotEmpty())
            val resultNode = reveal(resultSummary, action = false)
            val resultPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, resultSummary, false))
            val resultViewport = resultPath.asReversed().first {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
            }.boundsInRoot
            assertTrue(inside(Rect(resultNode.positionInRoot.x, resultNode.positionInRoot.y,
                resultNode.positionInRoot.x + resultNode.size.width, resultNode.positionInRoot.y + resultNode.size.height), resultViewport))
            saveImage(captureDirectory, "folder-local-result-compact.png", decor)
            assertEquals("Resting card names only confirmed groups and preserves all access warnings", 1,
                textNodes(sharingSummary).size)
            val sharing = reveal(sharingSummary, action = false)
            val sharingPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, sharingSummary, false))
            val sharingViewport = sharingPath.asReversed().first {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
            }.boundsInRoot
            val fullSharingBounds = Rect(sharing.positionInRoot.x, sharing.positionInRoot.y,
                sharing.positionInRoot.x + sharing.size.width, sharing.positionInRoot.y + sharing.size.height)
            assertTrue("Complete bounded group names and warnings must fit after ordinary scrolling: " +
                "layout=$fullSharingBounds viewport=$sharingViewport", inside(fullSharingBounds, sharingViewport))
            saveImage(captureDirectory, "folder-paused-compact.png", decor)
            assertTrue(textNodes("Space ID: ${initial.id}").isEmpty())
            assertTrue(textNodes("Folder URI: ${initial.treeUri}").isEmpty())
            assertTrue(textNodes("Remove from this device").isEmpty())
            val settings = reveal("Details & sharing")
            assertTrue(requireNotNull(settings.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "settings keyboard focus") {
                roots(decor).any { root -> clickable(root, "Details & sharing")?.let(::isFocused) == true }
            }
            var keyFailure: Throwable? = null
            try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
            catch (failure: Throwable) { keyFailure = failure; throw failure }
            finally {
                try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { keyFailure?.addSuppressed(failure) ?: throw failure }
            }
            awaitFrame(decor, "expanded folder settings") { textNodes("Folder URI: ${initial.treeUri}").isNotEmpty() }
            val expandedSettings = requireNotNull(clickable(roots(decor).single(), "Hide details & sharing"))
            assertEquals(settings.id, expandedSettings.id)
            assertTrue(isFocused(expandedSettings))
            assertEquals("Expanded", expandedSettings.config[SemanticsProperties.StateDescription])
            assertEquals(1, textNodes(resultExplanation).size)
            reveal(resultExplanation, action = false)
            for (label in listOf("Folder URI: ${initial.treeUri}", "Space ID: ${initial.id}", "Account ID: $TEST_SYNC_ACCOUNT",
                "Your files stay in this folder.")) assertTrue("Full saved context remains available: $label", textNodes(label).isNotEmpty())
            for (label in listOf("Sync mode: ${initial.mode.label}", "Manage sharing", "Remove from this device")) {
                val control = reveal(label)
                assertTrue(control.touchBoundsInRoot.height >= minimumTouchHeight)
            }
            val hideSettings = reveal("Hide details & sharing")
            assertTrue(requireNotNull(hideSettings.config[SemanticsActions.RequestFocus].action).invoke())
            assertTrue(requireNotNull(hideSettings.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "settings collapsed without changing the folder") { textNodes("Remove from this device").isEmpty() }
            assertTrue(textNodes(resultExplanation).isEmpty())
            assertEquals(initial, SyncRepository(application).sets().single())
            assertEquals(mutations, provider.mutations)
            assertEquals(recorded, prefs.getString(resultKey, null))
            assertEquals(cleanupError, prefs.getString("last_error", null))
            for ((label, expectedEnabled, image) in listOf(
                Triple("Resume", true, "folder-paused-compact.png"),
                Triple("Pause", false, "folder-enabled-compact.png"),
            )) {
                val target = reveal(label)
                assertFalse(target.config.contains(SemanticsProperties.Disabled))
                assertTrue(requireNotNull(target.config[SemanticsActions.RequestFocus].action).invoke())
                awaitFrame(decor, "$label keyboard focus") {
                    roots(decor).any { root -> clickable(root, label)?.let(::isFocused) == true }
                }
                val focusedPath = requireNotNull(path(roots(decor).single().semanticsOwner.rootSemanticsNode, label))
                val focused = focusedPath.last()
                val viewport = focusedPath.asReversed().first {
                    it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                }.boundsInRoot
                assertValidVisible(focused.boundsInRoot, decor.width, decor.height)
                assertValidVisible(focused.touchBoundsInRoot, decor.width, decor.height)
                assertTrue(inside(focused.boundsInRoot, viewport))
                assertTrue(inside(focused.touchBoundsInRoot, viewport))
                assertTrue(focused.boundsInRoot.height + 0.5f >= focused.size.height.toFloat())
                assertTrue(focused.boundsInRoot.width + 0.5f >= focused.size.width.toFloat())
                assertTrue(focused.touchBoundsInRoot.height >= minimumTouchHeight)
                val stateLabel = if (label == "Resume") "Paused on this device" else "Automatic sync enabled"
                assertTrue(textNodes(stateLabel).isNotEmpty())
                assertTrue("Current state precedes its lifecycle action", textNodes(stateLabel).first().positionInRoot.y < focused.positionInRoot.y)
                assertTrue("Lifecycle action precedes secondary configuration", focused.positionInRoot.y <
                    requireNotNull(clickable(roots(decor).single(), "Details & sharing")).positionInRoot.y)
                if (label == "Resume") {
                    assertFalse(roots(decor).any { clickable(it, "Sync now") != null })
                    assertTrue("Disabled sync remains an explicit secondary affordance", textNodes("Sync now").isNotEmpty())
                }
                if (label == "Pause") saveImage(captureDirectory, image, decor)
                assertTrue(requireNotNull(focused.config[SemanticsActions.OnClick].action).invoke())
                awaitFrame(decor, "$label owned preference completion") {
                    !owner.state.value.busy && owner.state.value.snapshot.sets.singleOrNull()?.enabled == expectedEnabled
                }
                assertEquals(initial.copy(enabled = expectedEnabled), SyncRepository(application).sets().single())
            }
            assertEquals(mutations, provider.mutations)
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
            // The original paused/Resume/Pause assertions above remain the baseline.
            // Each font gets its own actual operation hold, never a synthetic busy flag.
            // Busy has an infinite animation: deliver only bounded fixture frames,
            // as in the existing held-discovery renderer, before entering that state.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val repository = SyncRepository(application)
            val tokens = mutableSetOf<String>()
            for ((fontScale, suffix) in listOf(1f to "font1", 2f to "font2")) {
                if (activity.resources.configuration.fontScale != fontScale) {
                    controller.configurationChange(Configuration(activity.resources.configuration).apply {
                        this.fontScale = fontScale
                    })
                    activity = controller.get()
                    controller.visible()
                    decor = activity.window.decorView
                    assertSame(owner, ViewModelProvider(activity,
                        SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java])
                }
                awaitFrame(decor, "paused folder settled at $fontScale font scale") {
                    !owner.state.value.busy && !repository.busy.value &&
                        owner.state.value.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                        roots(decor).any { clickable(it, "Resume") != null }
                }
                assertRestingMetadata("Paused on this device")
                assertTrue(requireNotNull(reveal("Resume").config[SemanticsActions.OnClick].action).invoke())
                awaitFrame(decor, "ordinary Resume completed before Syncing capture") {
                    !owner.state.value.busy && repository.sets().single().enabled &&
                        owner.state.value.snapshot.sets.singleOrNull()?.enabled == true &&
                        roots(decor).any { clickable(it, "Pause") != null && clickable(it, "Sync now") != null }
                }
                assertRestingMetadata("Automatic sync enabled")
                val selected = repository.sets().single()
                val pauseId = reveal("Pause").id
                val sync = reveal("Sync now")
                val syncId = sync.id
                val entered = CountDownLatch(1)
                val release = CountDownLatch(1)
                val leavingCallback = CountDownLatch(1)
                val abort = java.util.concurrent.atomic.AtomicBoolean(false)
                val observed = java.util.concurrent.atomic.AtomicReference<SyncFolderActivity?>()
                val hookCalls = java.util.concurrent.atomic.AtomicInteger()
                val hookPhase = java.util.concurrent.atomic.AtomicReference("not-entered")
                val testThread = Thread.currentThread()
                val hookThread = java.util.concurrent.atomic.AtomicReference<String?>()
                val hookEnteredAt = java.util.concurrent.atomic.AtomicLong()
                val expiryEvidence = java.util.concurrent.atomic.AtomicReference<String?>()
                var framePhase = "not-started"
                var framePhaseAt = 0L
                val frameMaxMs = linkedMapOf<String, Long>()
                fun traceSyncFrame(next: String) {
                    val now = System.nanoTime()
                    if (framePhaseAt != 0L) {
                        val elapsed = TimeUnit.NANOSECONDS.toMillis(now - framePhaseAt)
                        frameMaxMs[framePhase] = maxOf(frameMaxMs[framePhase] ?: 0L, elapsed)
                    }
                    framePhase = next
                    framePhaseAt = if (next == "complete" || next == "failed") 0L else now
                }
                val callsBefore = provider.mutations
                val completionBefore = owner.state.value.completionRevision
                lateinit var beforeScoped: () -> Unit
                beforeScoped = {
                    hookCalls.incrementAndGet()
                    hookPhase.set("checking-admitted-activity")
                    if (abort.get()) throw kotlinx.coroutines.CancellationException("Owned rendering hold finished")
                    val current = repository.folderActivity(listOf(selected), TEST_SYNC_ACCOUNT,
                        TEST_SYNC_PROVIDER_GENERATION)
                    if (current == null) {
                        // Owner binding happens before syncOwned admission; do not capture that phase.
                        hookPhase.set("binding-before-activity")
                        provider.beforeScoped = beforeScoped
                    } else {
                        hookPhase.set("held-admitted-activity")
                        hookThread.set("${Thread.currentThread().name}; isMain=${Looper.myLooper() == Looper.getMainLooper()}")
                        hookEnteredAt.set(System.nanoTime())
                        observed.set(current)
                        entered.countDown()
                        try {
                            val released = release.await(20, TimeUnit.SECONDS)
                            if (!released) expiryEvidence.set(runCatching {
                                val state = owner.state.value
                                "busy=${state.busy}, ownerToken=${state.snapshot.folderActivity?.token}; " +
                                    testThread.stackTrace.take(24).joinToString("\n")
                            }.getOrElse { "Expiry diagnostic unavailable: ${it.javaClass.name}" })
                            check(released) { "Owned Syncing capture was not released" }
                            throw kotlinx.coroutines.CancellationException("Owned rendering hold finished")
                        } finally {
                            hookPhase.set("callback-left")
                            leavingCallback.countDown()
                        }
                    }
                }
                var heldFailure: Throwable? = null
                try {
                    provider.beforeScoped = beforeScoped
                    val clickStartedAt = System.nanoTime()
                    val accepted = requireNotNull(sync.config[SemanticsActions.OnClick].action).invoke()
                    val clickReturnedAt = System.nanoTime()
                    assertTrue(accepted)
                    awaitFrame(decor, "actual admitted Syncing label at $fontScale", diagnostics = {
                        runCatching {
                            val snapshot = owner.state.value.snapshot
                            val repositoryActivity = repository.folderActivity(listOf(selected), TEST_SYNC_ACCOUNT,
                                TEST_SYNC_PROVIDER_GENERATION)
                            "entered=${entered.count == 0L}, release=${release.count}, callbackLeft=${leavingCallback.count == 0L}, " +
                                "hookCalls=${hookCalls.get()}, hookPhase=${hookPhase.get()}, busy=${owner.state.value.busy}, " +
                                "repositoryBusy=${repository.busy.value}, observed=${observed.get()?.token}, " +
                                "repositoryToken=${repositoryActivity?.token}, ownerToken=${snapshot.folderActivity?.token}, " +
                                "sameOwnerObservation=${snapshot.folderActivity == observed.get()}, " +
                                "accountMatches=${snapshot.accountId == TEST_SYNC_ACCOUNT}, " +
                                "providerMatches=${snapshot.providerGeneration == TEST_SYNC_PROVIDER_GENERATION}, " +
                                "savedRowMatches=${snapshot.sets.singleOrNull() == selected}, " +
                                "syncingNodes=${textNodes("Syncing on this device").size}, " +
                                "completion=${owner.state.value.completionRevision}, errors=${snapshot.errors}, " +
                                "mutations=${provider.mutations}, scopedCalls=${provider.scopedAccounts.size}, " +
                                "unscopedCalls=${provider.unscopedRequests}, hookThread=${hookThread.get()}, " +
                                "hookElapsedMs=${hookEnteredAt.get().takeIf { it != 0L }?.let { TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - it) }}, " +
                                "clickStartedNs=$clickStartedAt, clickReturnedNs=$clickReturnedAt, " +
                                "clickElapsedMs=${TimeUnit.NANOSECONDS.toMillis(clickReturnedAt - clickStartedAt)}, " +
                                "framePhase=$framePhase, frameMaxMs=$frameMaxMs, expiryEvidence=${expiryEvidence.get()}"
                        }.getOrElse { "Syncing diagnostic unavailable: ${it.javaClass.name}" }
                    }, tracePhase = ::traceSyncFrame) {
                        entered.count == 0L && owner.state.value.busy &&
                            owner.state.value.snapshot.folderActivity == observed.get() &&
                            textNodes("Syncing on this device").size == 1
                    }
                    val running = checkNotNull(observed.get())
                    assertEquals(selected, running.set)
                    assertEquals(TEST_SYNC_PROVIDER_GENERATION, running.providerGeneration)
                    assertTrue("Each real invocation owns a fresh token", tokens.add(running.token))
                    assertEquals(completionBefore, owner.state.value.completionRevision)
                    assertEquals(callsBefore, provider.mutations)
                    assertEquals(recorded, prefs.getString(resultKey, null))
                    assertEquals(cleanupError, prefs.getString("last_error", null))
                    assertTrue(owner.state.value.snapshot.errors.contains(cleanupError))
                    // While syncing, the retained result includes its historical timestamp in
                    // the same text node; the current invocation has separate live progress.
                    for (label in listOf(name, selected.mode.label, "Last sync on this device: $time\n$resultSummary",
                        "Last conflict resolution: $time\n2 conflicts resolved automatically.")) {
                        assertEquals("The running state preserves full text: $label", 1, textNodes(label).size)
                    }
                    for ((label, expectedId) in listOf("Sync now" to syncId, "Pause" to pauseId)) {
                        val disabled = reveal(label)
                        assertEquals(expectedId, disabled.id)
                        assertTrue(disabled.config.contains(SemanticsProperties.Disabled))
                        assertTrue(disabled.touchBoundsInRoot.height >= minimumTouchHeight)
                        assertNull(clickable(roots(decor).single(), label))
                    }
                    val label = reveal("Syncing on this device", action = false)
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(label.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    val layout = layouts.single()
                    assertEquals("Syncing on this device", layout.layoutInput.text.text)
                    assertEquals(fontScale, layout.layoutInput.density.fontScale, 0.001f)
                    // The simple-text semantic result reconstructs a paragraph at the parent
                    // constraint width. Check complete text against the actual measured node.
                    val textFitsNode = layout.size == label.size && !layout.didOverflowHeight &&
                        !layout.multiParagraph.didExceedMaxLines && layout.lineCount > 0 &&
                        layout.getLineStart(0) == 0 &&
                        layout.getLineEnd(layout.lineCount - 1) == layout.layoutInput.text.length &&
                        (0 until layout.lineCount).all { line ->
                            !layout.isLineEllipsized(line) && layout.getLineLeft(line) >= -.5f &&
                                layout.getLineRight(line) <= label.size.width + .5f &&
                                layout.getLineTop(line) >= -.5f &&
                                layout.getLineBottom(line) <= label.size.height + .5f
                        } && layout.layoutInput.text.indices.all { offset ->
                            val bounds = layout.getBoundingBox(offset)
                            bounds.left >= -.5f && bounds.right <= label.size.width + .5f &&
                                bounds.top >= -.5f && bounds.bottom <= label.size.height + .5f
                        }
                    // Retain the raw semantic overflow flag as diagnostic evidence.
                    runCatching {
                        val input = layout.layoutInput
                        val lines = (0 until layout.lineCount).joinToString(";") { line ->
                            "$line:left=${layout.getLineLeft(line)},right=${layout.getLineRight(line)}," +
                                "top=${layout.getLineTop(line)},bottom=${layout.getLineBottom(line)}," +
                                "baseline=${layout.getLineBaseline(line)},end=${layout.getLineEnd(line)}," +
                                "ellipsized=${layout.isLineEllipsized(line)}"
                        }
                        println("Owned Syncing layout $suffix: requestedFontScale=$fontScale " +
                            "density=${input.density.density},fontScale=${input.density.fontScale}," +
                            "constraints=${input.constraints},style=${input.style}," +
                            "maxLines=${input.maxLines},softWrap=${input.softWrap},overflow=${input.overflow}," +
                            "direction=${input.layoutDirection},resultSize=${layout.size}," +
                            "widthOverflow=${layout.didOverflowWidth},heightOverflow=${layout.didOverflowHeight}," +
                            "visualOverflow=${layout.hasVisualOverflow},lineCount=${layout.lineCount}," +
                            "paragraphWidth=${layout.multiParagraph.width},paragraphHeight=${layout.multiParagraph.height}," +
                            "exceededMaxLines=${layout.multiParagraph.didExceedMaxLines}," +
                            "nodeId=${label.id},position=${label.positionInRoot},nodeSize=${label.size}," +
                            "visual=${label.boundsInRoot},touch=${label.touchBoundsInRoot},lines=[$lines]")
                    }.onFailure { diagnosticFailure -> runCatching {
                        println("Owned Syncing layout diagnostic failed: ${diagnosticFailure.javaClass.name}")
                    } }
                    if (!textFitsNode) runCatching {
                        saveImage(captureDirectory, "folder-syncing-overflow-$suffix.png", decor)
                    }.onFailure { diagnosticFailure -> runCatching {
                        println("Owned Syncing overflow capture failed: ${diagnosticFailure.javaClass.name}")
                    } }
                    assertTrue("Complete Syncing text must fit its actual visible node", textFitsNode)
                    assertNull("The held initial operation has no invented plan total", running.progress.plannedChanges)
                    val progressLabel = running.progress.summary()
                    val progressNode = reveal(progressLabel, action = false)
                    val progressLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(progressNode.config[SemanticsActions.GetTextLayoutResult].action).invoke(progressLayouts))
                    val progressLayout = progressLayouts.single()
                    assertEquals(progressLabel, progressLayout.layoutInput.text.text)
                    assertTrue(progressLayout.lineCount > 0 && !progressLayout.didOverflowHeight &&
                        !progressLayout.multiParagraph.didExceedMaxLines &&
                        progressLayout.getLineEnd(progressLayout.lineCount - 1) == progressLabel.length)
                    for (line in 0 until progressLayout.lineCount) {
                        assertFalse(progressLayout.isLineEllipsized(line))
                        assertTrue(progressLayout.getLineLeft(line) >= -.5f &&
                            progressLayout.getLineRight(line) <= progressNode.size.width + .5f &&
                            progressLayout.getLineTop(line) >= -.5f &&
                            progressLayout.getLineBottom(line) <= progressNode.size.height + .5f)
                    }
                    assertValidVisible(progressNode.boundsInRoot, decor.width, decor.height)
                    assertEquals(running, owner.state.value.snapshot.folderActivity)
                    assertEquals(1L, release.count)
                    saveImage(captureDirectory, "folder-syncing-compact-$suffix.png", decor)
                } catch (failure: Throwable) {
                    heldFailure = failure
                    throw failure
                } finally {
                    abort.set(true)
                    release.countDown()
                    try {
                        awaitFrame(decor, "original held Syncing operation settled before fixture cleanup") {
                            !owner.state.value.busy && !repository.busy.value &&
                                repository.folderActivity(repository.sets(), TEST_SYNC_ACCOUNT,
                                    TEST_SYNC_PROVIDER_GENERATION) == null &&
                                (entered.count != 0L || leavingCallback.count == 0L) &&
                                owner.state.value.snapshot.folderActivity == null &&
                                owner.state.value.completionRevision == completionBefore + 1L &&
                                textNodes("Syncing on this device").isEmpty()
                        }
                    } catch (cleanupFailure: Throwable) {
                        heldFailure?.addSuppressed(cleanupFailure) ?: throw cleanupFailure
                    } finally { provider.beforeScoped = null }
                }
                assertTrue(textNodes("Syncing on this device").isEmpty())
                assertEquals(completionBefore + 1L, owner.state.value.completionRevision)
                assertNull(owner.state.value.snapshot.folderActivity)
                assertEquals(selected, repository.sets().single())
                assertEquals(recorded, prefs.getString(resultKey, null))
                assertEquals(cleanupError, prefs.getString("last_error", null))
                assertEquals(callsBefore, provider.mutations)
                assertTrue(requireNotNull(reveal("Pause").config[SemanticsActions.OnClick].action).invoke())
                awaitFrame(decor, "ordinary Pause settled after capture") {
                    !owner.state.value.busy && !repository.sets().single().enabled
                }
            }
            assertEquals(initial, repository.sets().single())
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())

            // UI-only fixture, deliberately separate from the actual held-scan
            // evidence above. It does not claim a native transfer or byte audit.
            val file = SyncCurrentFile("Camera/November trip/Family-and-friends-at-the-riverside-report.zip",
                SyncFileDirection.Sending, 4L * 1024 * 1024, 20L * 1024 * 1024)
            val uiSet = initial.copy(enabled = true)
            val uiObservation = SyncFolderActivity("ui-only-file-payload", uiSet,
                TEST_SYNC_PROVIDER_GENERATION, null,
                SyncLocalProgress(SyncLocalPhase.Uploading, 0, 1, file))
            val mutationCount = provider.mutations
            activity.setContent {
                androidx.compose.runtime.CompositionLocalProvider(
                    androidx.compose.ui.platform.LocalDensity provides androidx.compose.ui.unit.Density(1f, 2f),
                ) {
                    com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme {
                        androidx.compose.material3.Surface {
                            androidx.compose.foundation.layout.Column(
                                androidx.compose.ui.Modifier.fillMaxSize().verticalScroll(androidx.compose.foundation.rememberScrollState()),
                            ) {
                                SyncSetCard(uiSet, true, TEST_SYNC_ACCOUNT, emptyList(), false,
                                    SyncLocalResultView.Unavailable, uiObservation,
                                    onRefreshSharing = {}, onSync = {}, onConfirmAccount = {}, onRemove = {},
                                    onModeChange = { false }, onEnabledChange = { false }, onReviewSharing = { _, _ -> })
                            }
                        }
                    }
                }
            }
            awaitFrame(decor, "UI-only current-file payload production card at font2") {
                textNodes(file.fileLabel()).size == 1 && textNodes(file.payloadSummary()).size == 1
            }
            reveal(file.fileLabel(), action = false)
            reveal(file.payloadSummary(), action = false)
            // Scope is the full current filename + bytes together, not every
            // lower action or historical card detail fitting one small viewport.
            for (text in listOf(file.fileLabel(), file.payloadSummary())) {
                val node = textNodes(text).single()
                val results = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(results))
                val layout = results.single()
                assertEquals(text, layout.layoutInput.text.text)
                assertEquals(2f, layout.layoutInput.density.fontScale, .001f)
                assertFalse(layout.didOverflowWidth)
                assertFalse(layout.didOverflowHeight)
                assertFalse(layout.multiParagraph.didExceedMaxLines)
                assertEquals(text.length, layout.getLineEnd(layout.lineCount - 1))
                for (line in 0 until layout.lineCount) {
                    assertFalse(layout.isLineEllipsized(line))
                    assertTrue(layout.getLineLeft(line) >= -.5f &&
                        layout.getLineRight(line) <= node.size.width + .5f &&
                        layout.getLineTop(line) >= -.5f &&
                        layout.getLineBottom(line) <= node.size.height + .5f)
                }
                assertTrue(node.boundsInRoot.height + .5f >= node.size.height &&
                    node.boundsInRoot.width + .5f >= node.size.width)
                assertValidVisible(node.boundsInRoot, decor.width, decor.height)
            }
            saveImage(captureDirectory, "folder-current-file-ui-only-font2.png", decor)
            assertEquals(initial, repository.sets().single())
            assertEquals(mutationCount, provider.mutations)
            assertFalse(owner.state.value.busy)
            assertNull(owner.state.value.snapshot.folderActivity)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (failure: Throwable) { cleanupFailure = failure }
            try { RuntimeEnvironment.setFontScale(baselineFontScale) }
            catch (failure: Throwable) {
                cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
            }
            try { ShadowChoreographer.setFrameDelay(choreographerFrameDelay) }
            catch (failure: Throwable) {
                cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
            }
            try { ShadowChoreographer.setPaused(choreographerWasPaused) }
            catch (failure: Throwable) {
                cleanupFailure = cleanupFailure?.also { it.addSuppressed(failure) } ?: failure
            }
            cleanupFailure?.let { primaryFailure?.addSuppressed(it) ?: throw it }
        }
    }

    private fun inspect(fontScale: Float, name: String) {
        RuntimeEnvironment.setFontScale(fontScale)
        val application = RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue("The Robolectric fixture must start with isolated empty preferences", prefs.all.isEmpty())
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        val backups = JSONArray().apply {
            repeat(8) { index ->
                put(JSONObject().put("path", "notes/project-$index/review-and-restoration-details.txt")
                    .put("name", ".centeralsync-backup-render-$index")
                    .put("tree", "content://test.documents/tree/root")
                    .put("id", "render-$index"))
            }
        }
        assertTrue(prefs.edit().putString("sets", "[]")
            .putString("retained_backups", backups.toString()).commit())
        val provider = installAccountTestProvider(application)
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            this.name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        assertTrue(ProviderAccess.read(application).allowed)
        AppInitializer.getInstance(application).initializeComponent(WorkManagerInitializer::class.java)
        val output = captureDirectory
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        var primaryFailure: Throwable? = null
        try {
            val activity = controller.setup().visible().get()
            val decor = activity.window.decorView
            val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(application))[SyncForegroundOwner::class.java]
            awaitFrame(decor, "discovery and actual empty-state controls", diagnostics = {
                val state = owner.state.value
                val currentRoots = roots(decor)
                val root = currentRoots.singleOrNull()
                val controls = listOf("Add folder", "Add a folder", "Show backup details")
                    .associateWith { label -> root?.let {
                        if (label == "Add folder") folderFab(it) != null else clickable(it, label) != null
                    } == true }
                "busy=${state.busy}; account_matches=${state.snapshot.accountId == TEST_SYNC_ACCOUNT}; " +
                    "set_count=${state.snapshot.sets.size}; available_count=${state.snapshot.available.size}; " +
                    "root_count=${currentRoots.size}; controls=$controls"
            }) {
                val state = owner.state.value
                !state.busy && state.snapshot.accountId == TEST_SYNC_ACCOUNT &&
                    state.snapshot.sets.isEmpty() && state.snapshot.available.isEmpty() &&
                    roots(decor).singleOrNull()?.let {
                        folderFab(it) != null && clickable(it, "Add a folder") != null &&
                            clickable(it, "Show backup details") != null
                    } == true
            }
            assertTrue(owner.state.value.snapshot.errors.isEmpty())
            assertEquals(fontScale, activity.resources.configuration.fontScale, 0.001f)
            assertEquals(1f, activity.resources.displayMetrics.density, 0.001f)
            val mutationsAfterDiscovery = provider.mutations
            val firstRoot = roots(decor).single()
            val expand = requireNotNull(clickable(firstRoot, "Show backup details"))
            assertTrue(requireNotNull(expand.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "expanded recovery details") {
                roots(decor).singleOrNull()?.let {
                    clickable(it, "Hide backup details") != null && backupDetailsRendered(it)
                } == true
            }
            saveImage(output, "$name-expanded.png", decor)
            fun toolbarRefresh(): SemanticsNode {
                val currentRoot = roots(decor).single()
                val unmerged = buildList<SemanticsNode> {
                    fun visit(node: SemanticsNode) {
                        add(node)
                        node.children.forEach(::visit)
                    }
                    visit(currentRoot.semanticsOwner.unmergedRootSemanticsNode)
                }
                val icon = unmerged.single { node ->
                    node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription] == listOf("Refresh and sync") &&
                        !node.config.contains(SemanticsActions.OnClick)
                }
                val action = generateSequence(icon.parent) { it.parent }.first {
                    it.config.contains(SemanticsActions.OnClick)
                }
                fun raw(node: SemanticsNode) = Rect(node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                val title = unmerged.filter { node ->
                    node.config.contains(SemanticsProperties.Text) &&
                        node.config[SemanticsProperties.Text].any { it.text.trim() == BuildConfig.APP_DISPLAY_NAME }
                }
                println("Standalone toolbar font=$fontScale root=${decor.width}x${decor.height} " +
                    "action=${action.id} raw=${raw(action)} visual=${action.boundsInRoot} touch=${action.touchBoundsInRoot} " +
                    "focused=${isFocused(action)} iconRaw=${raw(icon)} iconVisual=${icon.boundsInRoot} " +
                    "title=${title.map { "raw=${raw(it)} visual=${it.boundsInRoot}" }}")
                listOf(raw(action), action.boundsInRoot, action.touchBoundsInRoot, raw(icon), icon.boundsInRoot).forEach {
                    assertValidVisible(it, decor.width, decor.height)
                }
                assertTrue("Complete Refresh icon must not be clipped", icon.boundsInRoot.width + .5f >= icon.size.width &&
                    icon.boundsInRoot.height + .5f >= icon.size.height)
                assertTrue("Complete Refresh action must not be clipped", action.boundsInRoot.width + .5f >= action.size.width &&
                    action.boundsInRoot.height + .5f >= action.size.height)
                assertTrue("Refresh keeps a full48dp target", action.touchBoundsInRoot.width >= 48f && action.touchBoundsInRoot.height >= 48f)
                assertFalse(action.config.contains(SemanticsProperties.Disabled))
                return action
            }
            toolbarRefresh()
            val root = roots(decor).single()
            val scroll = scrollPath(root)
            val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
            val maxBefore = range.maxValue()
            val currentBefore = range.value()
            assertTrue("Long recovery details must actually overflow", maxBefore.isFinite() && maxBefore > 0f)
            assertTrue(currentBefore.isFinite() && maxBefore >= currentBefore)
            if (maxBefore - currentBefore > 0.5f) {
                assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action)
                    .invoke(0f, maxBefore - currentBefore))
            }
            awaitFrame(decor, "actual scroll container reaching its current end") {
                val currentRoot = roots(decor).singleOrNull() ?: return@awaitFrame false
                val currentRange = scrollPath(currentRoot).config[SemanticsProperties.VerticalScrollAxisRange]
                val maximum = currentRange.maxValue()
                val value = currentRange.value()
                maximum.isFinite() && value.isFinite() && maximum > 0f && maximum - value <= 0.5f
            }
            val finalRoot = roots(decor).single()
            finalRoot.measureAndLayoutForTest()
            val add = requireNotNull(clickable(finalRoot, "Add a folder"))
            val fab = requireNotNull(folderFab(finalRoot))
            val addVisual = add.boundsInRoot
            val fabVisual = fab.boundsInRoot
            val addTouch = add.touchBoundsInRoot
            val fabTouch = fab.touchBoundsInRoot
            val finalRange = scrollPath(finalRoot).config[SemanticsProperties.VerticalScrollAxisRange]
            saveImage(output, "$name-at-end.png", decor)
            val geometry = JSONObject().put("host_only", true).put("font_scale", fontScale)
                .put("density", activity.resources.displayMetrics.density)
                .put("decor_width", decor.width).put("decor_height", decor.height)
                .put("root_width", finalRoot.view.width).put("root_height", finalRoot.view.height)
                .put("scroll_value", finalRange.value()).put("scroll_max", finalRange.maxValue())
                .put("add_visual", rectangle(addVisual)).put("fab_visual", rectangle(fabVisual))
                .put("add_touch", rectangle(addTouch)).put("fab_touch", rectangle(fabTouch))
                .put("sets", prefs.getString("sets", null))
                .put("backup_records_unchanged", backups.toString() == prefs.getString("retained_backups", null))
                .put("pending_picker", PendingFolderPicker(prefs).hasPending())
                .put("persisted_grants", application.contentResolver.persistedUriPermissions.size)
                .put("provider_mutations_before", mutationsAfterDiscovery).put("provider_mutations_after", provider.mutations)
            output?.let {
                Files.newBufferedWriter(File(it, "$name-geometry.json").toPath(), Charsets.UTF_8, CREATE_NEW, WRITE)
                    .use { writer -> writer.write(geometry.toString(2) + "\n") }
            }
            assertEquals(320, decor.width)
            assertEquals(480, decor.height)
            listOf(addVisual, fabVisual, addTouch, fabTouch).forEach {
                assertValidVisible(it, finalRoot.view.width, finalRoot.view.height)
            }
            assertEquals("[]", prefs.getString("sets", null))
            assertEquals(backups.toString(), prefs.getString("retained_backups", null))
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
            assertEquals("Expanding and scrolling must not mutate Provider resources; " +
                "foreground=${owner.state.value}\n${provider.mutationDiagnostics()}", mutationsAfterDiscovery, provider.mutations)
            assertFalse("Visible Add button and Folder FAB overlap: $geometry", intersects(addVisual, fabVisual))
            assertFalse("Add button and Folder FAB touch targets overlap: $geometry", intersects(addTouch, fabTouch))
            val availableId = "e".repeat(32)
            val availableName = "Shared project notes and reference material available from another device"
            provider.availableResources = syncFixtureResources(application, mapOf(availableId to availableName))
            val availableGroupId = "a".repeat(32)
            provider.groups = JSONArray().put(JSONObject().put("id", availableGroupId).put("name", "Project team")
                .put("resources", JSONArray().apply {
                    syncResourceKinds(availableId).keys.forEach { id ->
                        put(JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", id))
                    }
                }))
            assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
            awaitFrame(decor, "available folder discovered through the actual owner") {
                !owner.state.value.busy && owner.state.value.snapshot.available.singleOrNull()?.id == availableId &&
                    roots(decor).flatMap(::semanticNodes).any { node ->
                        node.config.contains(SemanticsProperties.Text) &&
                            node.config[SemanticsProperties.Text].any { it.text == "No folders set up here." }
                    }
            }
            var catalogMutations = provider.mutations
            fun catalogTexts() = roots(decor).flatMap(::semanticNodes).filter {
                it.config.contains(SemanticsProperties.Text)
            }.flatMap { it.config[SemanticsProperties.Text] }.map { it.text }
            fun collection() = semanticNodes(roots(decor).single()).single {
                it.config.contains(SemanticsActions.ScrollToIndex) && it.config.contains(SemanticsActions.ScrollBy)
            }
            fun collectionItem(index: Int) {
                assertTrue(requireNotNull(collection().config[SemanticsActions.ScrollToIndex].action).invoke(index))
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            }
            fun collectionIndex(key: String): Int {
                val node = collection()
                assertTrue(node.config.contains(SemanticsProperties.IndexForKey))
                return node.config[SemanticsProperties.IndexForKey].invoke(key).also {
                    assertTrue("Current collection must contain exact key $key", it >= 0)
                }
            }
            assertTrue("Quiet history follows the available folder",
                collectionIndex("available:$availableId") < collectionIndex("sync-info"))
            assertFalse(catalogTexts().contains("On this device"))
            assertFalse(catalogTexts().contains("No folders set up here. Choose an available folder or add one."))
            var lastGeometry = ""
            fun revealCatalog(label: String, inSetupDialog: Boolean = false, configuredCollection: Boolean = false): SemanticsNode {
                var previousScroll: Float? = null
                var stableFrames = 0
                var pendingStep = false
                var moved = false
                var lastDelta = 0f
                var attempts = 0
                var found: SemanticsNode? = null
                awaitFrame(decor, "available folder control $label", diagnostics = { lastGeometry }) {
                    val currentRoot = if (inSetupDialog) {
                        ownedAvailableDialogRoots(activity).singleOrNull()?.also { it.measureAndLayoutForTest() }
                            ?: return@awaitFrame false
                    } else roots(decor).single()
                    val scroll = semanticNodes(currentRoot).single { it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                        it.config.contains(SemanticsActions.ScrollBy) &&
                        (!configuredCollection || it.config.contains(SemanticsActions.ScrollToIndex)) }
                    val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                    val value = range.value()
                    val maximum = range.maxValue()
                    assertTrue(value.isFinite() && maximum.isFinite())
                    val previous = previousScroll
                    if (previous != null && kotlin.math.abs(value - previous) <= .01f) stableFrames++
                    else {
                        if (pendingStep && previous != null) moved = true
                        stableFrames = 0
                    }
                    previousScroll = value
                    val atBoundary = if (lastDelta < 0f) value <= .01f else kotlin.math.abs(maximum - value) <= .01f
                    val settled = !pendingStep || stableFrames >= 2 && (moved || atBoundary)
                    val node = clickable(currentRoot, label) ?: semanticNodes(currentRoot).firstOrNull {
                        it.config.contains(SemanticsProperties.Text) && it.config[SemanticsProperties.Text].any { text -> text.text == label }
                    }
                    val fixedSetupAction = inSetupDialog && label in listOf("Choose local folder", "Cancel") &&
                        node != null && generateSequence(node.parent) { it.parent }.none { it.id == scroll.id }
                    val viewport = if (fixedSetupAction) Rect(0f, 0f, currentRoot.view.width.toFloat(),
                        currentRoot.view.height.toFloat()) else scroll.boundsInRoot
                    fun inside(rect: Rect) = rect.left.isFinite() && rect.top.isFinite() && rect.right.isFinite() && rect.bottom.isFinite() &&
                        rect.width > 0f && rect.height > 0f && rect.left >= viewport.left - .5f && rect.right <= viewport.right + .5f &&
                        rect.top >= viewport.top - .5f && rect.bottom <= viewport.bottom + .5f
                    lastGeometry = "range=$value/$maximum viewport=$viewport attempts=$attempts settled=$settled " +
                        "position=${node?.positionInRoot} size=${node?.size} visual=${node?.boundsInRoot} touch=${node?.touchBoundsInRoot}"
                    if (settled && node != null && node.boundsInRoot.width + .5f >= node.size.width && node.boundsInRoot.height + .5f >= node.size.height &&
                        inside(node.boundsInRoot) && inside(node.touchBoundsInRoot) &&
                        (!node.config.contains(SemanticsActions.OnClick) ||
                            node.touchBoundsInRoot.height + .5f >= 48f * activity.resources.displayMetrics.density)) {
                        found = node
                        true
                    } else {
                        if (settled && attempts < 8) {
                            // LazyColumn's range is an index estimate, not a pixel destination.
                            // Scroll pixels from actual layout geometry; use the range only to observe settling.
                            val limit = (viewport.height / 2f).coerceAtLeast(1f)
                            val delta = if (node == null) limit else
                                (node.positionInRoot.y + node.size.height / 2f - (viewport.top + viewport.bottom) / 2f)
                                    .coerceIn(-limit, limit)
                            if (kotlin.math.abs(delta) > .5f) {
                                assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                                pendingStep = true
                                moved = false
                                stableFrames = 0
                                lastDelta = delta
                                attempts++
                            }
                        }
                        false
                    }
                }
                return requireNotNull(found)
            }
            revealCatalog(availableName)
            revealCatalog("Folder access: Read and write")
            revealCatalog("Shared with 1 group\nGroup: Project team")
            val restingDetails = revealCatalog("Folder details")
            assertTrue(requireNotNull(restingDetails.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "available sharing disclosure expands without setup") {
                clickable(roots(decor).single(), "Hide folder details") != null
            }
            revealCatalog("Group: Project team")
            revealCatalog("Group ID: $availableGroupId")
            revealCatalog("Access account ID: $TEST_SYNC_ACCOUNT")
            assertTrue(requireNotNull(revealCatalog("Hide folder details").config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "available sharing disclosure collapses") {
                clickable(roots(decor).single(), "Folder details") != null
            }
            val setup = revealCatalog("Set up folder")
            assertEquals(listOf("Set up folder $availableName"), setup.config[SemanticsProperties.ContentDescription])
            assertEquals("sync:available:$TEST_SYNC_ACCOUNT:$availableId:setup", setup.config[SemanticsProperties.TestTag])
            val detailsLabel = "Folder details"
            val details = requireNotNull(clickable(roots(decor).single(), detailsLabel))
            assertEquals(listOf("Folder details for $availableName"),
                details.config[SemanticsProperties.ContentDescription])
            assertEquals("sync:available:$TEST_SYNC_ACCOUNT:$availableId:details", details.config[SemanticsProperties.TestTag])
            assertTrue("Setup precedes identity inspection in the wrapping action row",
                setup.positionInRoot.y <= details.positionInRoot.y + .5f)
            assertFalse("Separate setup and identity targets do not overlap", intersects(setup.touchBoundsInRoot, details.touchBoundsInRoot))
            val parentRoot = roots(decor).single()
            fun windowInfo(root: ViewRootForTest) = org.robolectric.util.ReflectionHelpers
                .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo")
            fun windowObservation(root: ViewRootForTest) =
                "viewWindow=${root.view.hasWindowFocus()} composeWindow=${windowInfo(root).isWindowFocused} viewFocus=${root.view.hasFocus()}"
            println("Available setup initial parent before window event: ${windowObservation(parentRoot)}")
            // visible() attaches the Activity but Robolectric does not deliver window focus itself.
            controller.windowFocusChanged(true)
            awaitFrame(decor, "owned catalog window receives focus") {
                parentRoot.view.hasWindowFocus() && windowInfo(parentRoot).isWindowFocused
            }
            println("Available setup initial parent after window event: ${windowObservation(parentRoot)}")
            val inputMode = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                parentRoot, "getInputModeManager")
            assertTrue(inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
            awaitFrame(decor, "catalog keyboard mode") { inputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard }
            val refreshBeforeFocus = toolbarRefresh()
            assertTrue(requireNotNull(refreshBeforeFocus.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "standalone Refresh keeps visible keyboard focus") {
                toolbarRefresh().let { it.id == refreshBeforeFocus.id && isFocused(it) }
            }
            // Same existing capture, now with the exact toolbar action focused; no Refresh is dispatched.
            saveImage(output, "$name-available-folder.png", decor)
            assertTrue(requireNotNull(revealCatalog("Set up folder").config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "setup keyboard focus") { clickable(roots(decor).single(), "Set up folder")?.let(::isFocused) == true }
            val launchBeforeSetup = shadowOf(activity).peekNextStartedActivity()
            var enterFailure: Throwable? = null
            try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
            catch (failure: Throwable) { enterFailure = failure; throw failure }
            finally {
                try { assertTrue(activity.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { enterFailure?.addSuppressed(failure) ?: throw failure }
            }
            fun awaitSetup(description: String, expectedName: String = availableName, ready: (ViewRootForTest) -> Boolean = { true }) {
                awaitFrame(decor, description, diagnostics = {
                    "dialogs=${ownedAvailableDialogRoots(activity).size}; busy=${owner.state.value.busy}; $lastGeometry"
                }) {
                    val dialog = ownedAvailableDialogRoots(activity).singleOrNull() ?: return@awaitFrame false
                    dialog.measureAndLayoutForTest()
                    dialogTexts(dialog).contains(expectedName) && ready(dialog)
                }
            }
            fun focusOwnedSetupWindow() {
                val dialog = ownedAvailableDialogRoots(activity).single()
                assertTrue(dialog.view.isAttachedToWindow && dialog.view.isShown)
                println("Available setup before dialog window event: parent=${windowObservation(parentRoot)} dialog=${windowObservation(dialog)}")
                controller.windowFocusChanged(false)
                val viewRoot = org.robolectric.util.ReflectionHelpers.callInstanceMethod<Any>(dialog.view, "getViewRootImpl")
                org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(viewRoot)
                    .callWindowFocusChanged(true)
                awaitSetup("only the actual owned dialog window receives focus") { current ->
                    current === dialog && !parentRoot.view.hasWindowFocus() && !windowInfo(parentRoot).isWindowFocused &&
                        current.view.hasWindowFocus() && windowInfo(current).isWindowFocused
                }
                println("Available setup after dialog window event: parent=${windowObservation(parentRoot)} dialog=${windowObservation(dialog)}")
            }
            fun assertNoPickerEffect() {
                assertFalse("Setup presentation cannot dispatch a picker", PendingFolderPicker(prefs).hasPending())
                assertSame("Setup presentation starts no activity", launchBeforeSetup, shadowOf(activity).peekNextStartedActivity())
                assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
                assertEquals("Presentation actions do not mutate resources", catalogMutations, provider.mutations)
            }
            fun modeSelected(root: ViewRootForTest, mode: SyncMode): Boolean =
                clickable(root, mode.label)?.let { node ->
                    node.config.contains(SemanticsProperties.Selected) && node.config[SemanticsProperties.Selected]
                } == true
            fun assertSelectedHeader(expectedName: String = availableName) {
                val dialog = ownedAvailableDialogRoots(activity).single()
                val dialogLocation = IntArray(2).also(dialog.view::getLocationOnScreen)
                val hostLocation = IntArray(2).also(decor::getLocationOnScreen)
                assertValidVisible(Rect((dialogLocation[0] - hostLocation[0]).toFloat(),
                    (dialogLocation[1] - hostLocation[1]).toFloat(),
                    (dialogLocation[0] - hostLocation[0] + dialog.view.width).toFloat(),
                    (dialogLocation[1] - hostLocation[1] + dialog.view.height).toFloat()), decor.width, decor.height)
                val scroll = semanticNodes(dialog).single { it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                    it.config.contains(SemanticsActions.ScrollBy) }
                assertTrue("The bounded mode/details viewport remains usable", scroll.boundsInRoot.height > 0f)
                val header = semanticNodes(dialog).single { node ->
                    node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == expectedName } &&
                        generateSequence(node.parent) { it.parent }.none { it.id == scroll.id } &&
                        node.positionInRoot.y < scroll.boundsInRoot.top
                }
                assertValidVisible(header.boundsInRoot, dialog.view.width, dialog.view.height)
                assertTrue("Fixed selected-folder context is not clipped", header.boundsInRoot.height + .5f >= header.size.height)
                assertTrue(header.boundsInRoot.bottom <= scroll.boundsInRoot.top + .5f)
                val cancel = requireNotNull(clickable(dialog, "Cancel"))
                assertTrue("Cancel is outside the narrow scrolling content",
                    generateSequence(cancel.parent) { it.parent }.none { it.id == scroll.id })
                assertValidVisible(cancel.boundsInRoot, dialog.view.width, dialog.view.height)
                assertValidVisible(cancel.touchBoundsInRoot, dialog.view.width, dialog.view.height)
                assertTrue(cancel.boundsInRoot.height + .5f >= cancel.size.height)
                assertTrue(cancel.touchBoundsInRoot.top >= scroll.boundsInRoot.bottom - .5f)
                assertTrue(cancel.touchBoundsInRoot.width >= 48f * activity.resources.displayMetrics.density)
                assertTrue(cancel.touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
            }
            fun selectedLauncher(): SemanticsNode = semanticNodes(roots(decor).single()).single { node ->
                node.config.contains(SemanticsProperties.TestTag) &&
                    node.config[SemanticsProperties.TestTag] == "sync:available:$TEST_SYNC_ACCOUNT:$availableId:setup" &&
                    node.config.contains(SemanticsActions.OnClick)
            }
            fun assertDismissedToExactLauncher(stage: String) {
                awaitFrame(decor, stage) { ownedAvailableDialogRoots(activity).isEmpty() }
                val launcher = selectedLauncher()
                println("Available setup return $stage font=$fontScale id=${launcher.id} focused=${isFocused(launcher)} " +
                    "bounds=${launcher.boundsInRoot} touch=${launcher.touchBoundsInRoot}")
                assertEquals("Dialog returns to the same exact folder control", setup.id, launcher.id)
                println("Available setup return before parent window event: ${windowObservation(parentRoot)}")
                // The owned dialog is absent. Deliver only the normal OS parent-window notification;
                // product code must restore the exact control without test-side focus or scrolling.
                controller.windowFocusChanged(true)
                // Keep the first uncorrected focus sample above. Product restoration runs after
                // dialog disposal; require focus and full geometry together within the same deadline.
                // Do not correct focus or scroll: observe the ordinary return after the dialog is gone.
                val returnSamples = mutableListOf<String>()
                fun sampleReturn(node: SemanticsNode?) {
                    val sample = runCatching {
                        val ancestors = node?.let { generateSequence(it.parent) { parent -> parent.parent }.toList() }.orEmpty()
                        val scrolls = ancestors.filter { it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }.take(4)
                        "id=${node?.id} focused=${node?.let(::isFocused)} position=${node?.positionInRoot} size=${node?.size} " +
                            "parentWindow=${windowObservation(parentRoot)} inputMode=${inputMode.inputMode} " +
                            "visual=${node?.boundsInRoot} touch=${node?.touchBoundsInRoot} " +
                            "scrolls=${scrolls.map { ancestor ->
                                val range = ancestor.config[SemanticsProperties.VerticalScrollAxisRange]
                                "${ancestor.id}:${ancestor.boundsInRoot}:${range.value()}/${range.maxValue()}"
                            }} errorPresent=${owner.state.value.snapshot.errors.isNotEmpty()} dialogs=${ownedAvailableDialogRoots(activity).size}"
                    }.getOrElse { "observationFailure=${it.javaClass.simpleName}" }
                    if (returnSamples.size == 12) returnSamples.removeAt(6)
                    returnSamples += sample
                }
                sampleReturn(launcher)
                try {
                    awaitFrame(decor, "$stage with the exact launcher visibly settled", diagnostics = { returnSamples.joinToString(" | ") }) {
                        val current = semanticNodes(roots(decor).single()).singleOrNull { node ->
                            node.config.contains(SemanticsProperties.TestTag) &&
                                node.config[SemanticsProperties.TestTag] == "sync:available:$TEST_SYNC_ACCOUNT:$availableId:setup" &&
                                node.config.contains(SemanticsActions.OnClick)
                        }
                        sampleReturn(current)
                        if (current == null || current.id != setup.id || !isFocused(current) || ownedAvailableDialogRoots(activity).isNotEmpty() ||
                            !parentRoot.view.hasWindowFocus() || !windowInfo(parentRoot).isWindowFocused) {
                            false
                        } else {
                            val viewport = generateSequence(current.parent) { it.parent }
                                .firstOrNull { it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }?.boundsInRoot
                            val raw = Rect(current.positionInRoot.x, current.positionInRoot.y,
                                current.positionInRoot.x + current.size.width, current.positionInRoot.y + current.size.height)
                            fun inside(rect: Rect, outer: Rect) = rect.left.isFinite() && rect.top.isFinite() &&
                                rect.right.isFinite() && rect.bottom.isFinite() && rect.width > 0f && rect.height > 0f &&
                                rect.left >= outer.left - .5f && rect.top >= outer.top - .5f &&
                                rect.right <= outer.right + .5f && rect.bottom <= outer.bottom + .5f
                            val screen = Rect(0f, 0f, decor.width.toFloat(), decor.height.toFloat())
                            viewport != null && inside(viewport, screen) &&
                                current.boundsInRoot.width + .5f >= current.size.width &&
                                current.boundsInRoot.height + .5f >= current.size.height &&
                                current.touchBoundsInRoot.width + .5f >= 48f * activity.resources.displayMetrics.density &&
                                current.touchBoundsInRoot.height + .5f >= 48f * activity.resources.displayMetrics.density &&
                                listOf(raw, current.boundsInRoot, current.touchBoundsInRoot).all { inside(it, viewport) }
                        }
                    }
                    val settled = selectedLauncher()
                    assertEquals(setup.id, settled.id)
                    assertTrue(isFocused(settled))
                    assertValidVisible(settled.boundsInRoot, decor.width, decor.height)
                    assertValidVisible(settled.touchBoundsInRoot, decor.width, decor.height)
                } catch (failure: Throwable) {
                    try {
                        println("Available setup uncorrected return font=$fontScale stage=$stage samples=$returnSamples")
                        saveImage(output, "$name-available-folder-return-failure.png", decor)
                    } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                    throw failure
                }
                assertNoPickerEffect()
            }
            awaitSetup("available folder opens one owned dialog without a chooser")
            focusOwnedSetupWindow()
            assertSelectedHeader()
            assertNoPickerEffect()
            assertEquals(true, owner.state.value.snapshot.available.single().canWrite)
            assertTrue(modeSelected(ownedAvailableDialogRoots(activity).single(), SyncMode.SendReceive))
            val writableModes = SyncMode.entries.map { mode ->
                requireNotNull(clickable(ownedAvailableDialogRoots(activity).single(), mode.label))
            }
            writableModes.zipWithNext().forEach { (before, after) ->
                assertTrue("Writable setup keeps its original mode order",
                    before.positionInRoot.y + before.size.height <= after.positionInRoot.y + .5f)
            }
            val choose = revealCatalog("Choose local folder", inSetupDialog = true)
            assertEquals(listOf("Choose local folder for $availableName"),
                choose.config[SemanticsProperties.ContentDescription])
            assertEquals("sync:setup:$TEST_SYNC_ACCOUNT:$availableId:choose", choose.config[SemanticsProperties.TestTag])
            assertSelectedHeader()
            val dialog = ownedAvailableDialogRoots(activity).single()
            println("Available setup actual dialog font=$fontScale root=${dialog.view.width}x${dialog.view.height} " +
                "choose=${choose.boundsInRoot} touch=${choose.touchBoundsInRoot}; $lastGeometry")
            // Retain the existing filename, now drawing the actual dialog root rather than its background Activity.
            saveImage(output, "$name-available-folder-expanded.png", dialog.view)
            val receiveOnly = revealCatalog(SyncMode.ReceiveOnly.label, inSetupDialog = true)
            assertFalse(receiveOnly.config.contains(SemanticsProperties.Disabled))
            assertEquals(Role.RadioButton, receiveOnly.config[SemanticsProperties.Role])
            assertTrue(requireNotNull(receiveOnly.config[SemanticsActions.OnClick].action).invoke())
            awaitSetup("mode changes only the local setup draft") { root ->
                modeSelected(root, SyncMode.ReceiveOnly)
            }
            for (mode in SyncMode.entries) {
                val control = requireNotNull(clickable(ownedAvailableDialogRoots(activity).single(), mode.label))
                assertFalse("Writable fixture keeps the existing supported modes enabled", control.config.contains(SemanticsProperties.Disabled))
                assertEquals(mode == SyncMode.ReceiveOnly, modeSelected(ownedAvailableDialogRoots(activity).single(), mode))
            }
            assertNoPickerEffect()
            val snapshotBeforeRename = owner.state.value.snapshot
            val availableBeforeRename = snapshotBeforeRename.available.single()
            val dialogBeforeRename = ownedAvailableDialogRoots(activity).single()
            val renamedAvailableName = "Renamed shared project notes"
            // Rename and restore through ordinary discovery without replacing the owned dialog or its draft.
            for (expectedName in listOf(renamedAvailableName, availableName)) {
                provider.availableResources = syncFixtureResources(application, mapOf(availableId to expectedName))
                assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
                awaitFrame(decor, "discovery changes only the available folder's displayed name") {
                    val current = owner.state.value.snapshot
                    !owner.state.value.busy && current.available == listOf(availableBeforeRename.copy(name = expectedName)) &&
                        current.accountId == snapshotBeforeRename.accountId &&
                        current.providerGeneration == snapshotBeforeRename.providerGeneration
                }
                catalogMutations = provider.mutations
                awaitSetup("name refresh retains the same dialog and ReceiveOnly draft", expectedName) { root ->
                    root === dialogBeforeRename && modeSelected(root, SyncMode.ReceiveOnly) &&
                        !dialogTexts(root).contains(if (expectedName == availableName) renamedAvailableName else availableName)
                }
                assertSelectedHeader(expectedName)
                val renamedChoose = revealCatalog("Choose local folder", inSetupDialog = true)
                assertEquals(listOf("Choose local folder for $expectedName"),
                    renamedChoose.config[SemanticsProperties.ContentDescription])
                assertEquals("sync:setup:$TEST_SYNC_ACCOUNT:$availableId:choose", renamedChoose.config[SemanticsProperties.TestTag])
                assertNoPickerEffect()
            }
            val setupError = "Synthetic local setup feedback"
            owner.reportLocalFailure(IllegalStateException(setupError))
            awaitSetup("local feedback remains inside the modal with the same selected mode") { root ->
                dialogTexts(root).contains(setupError) && modeSelected(root, SyncMode.ReceiveOnly)
            }
            revealCatalog(setupError, inSetupDialog = true)
            assertSelectedHeader()
            assertNoPickerEffect()
            val dialogDetails = revealCatalog(detailsLabel, inSetupDialog = true)
            assertEquals(listOf("Folder details for $availableName"), dialogDetails.config[SemanticsProperties.ContentDescription])
            assertEquals("sync:setup:$TEST_SYNC_ACCOUNT:$availableId:details", dialogDetails.config[SemanticsProperties.TestTag])
            assertTrue(requireNotNull(dialogDetails.config[SemanticsActions.OnClick].action).invoke())
            awaitSetup("available dialog reveals its full selected identity") { root ->
                dialogTexts(root).contains("Space ID: $availableId") && dialogTexts(root).contains("Account ID: $TEST_SYNC_ACCOUNT")
            }
            // The compact fixed header may elide. Details must retain the complete name.
            val fullName = unmergedNodes(ownedAvailableDialogRoots(activity).single()).last { node ->
                node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == availableName }
            }
            val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
            assertTrue(requireNotNull(fullName.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single()
            assertEquals(availableName, layout.layoutInput.text.text)
            assertEquals(availableName.length, layout.getLineEnd(layout.lineCount - 1))
            repeat(layout.lineCount) {
                assertFalse(layout.isLineEllipsized(it))
                assertTrue(layout.getLineLeft(it) >= -.5f && layout.getLineRight(it) <= fullName.size.width + .5f)
            }
            revealCatalog("Space ID: $availableId", inSetupDialog = true)
            assertSelectedHeader()
            revealCatalog("Account ID: $TEST_SYNC_ACCOUNT", inSetupDialog = true)
            assertSelectedHeader()
            val cancel = revealCatalog("Cancel", inSetupDialog = true)
            assertSelectedHeader()
            assertTrue(requireNotNull(cancel.config[SemanticsActions.OnClick].action).invoke())
            assertDismissedToExactLauncher("Cancel returns to the selected catalog row")

            // Recomposition/catalog order must not retarget an already open dialog to a neighboring offer.
            assertTrue(requireNotNull(selectedLauncher().config[SemanticsActions.OnClick].action).invoke())
            awaitSetup("reopened exact folder retains its chosen mode") { root ->
                modeSelected(root, SyncMode.ReceiveOnly)
            }
            focusOwnedSetupWindow()
            val neighborId = "d".repeat(32)
            val neighborName = "Another available folder"
            provider.availableResources = syncFixtureResources(application,
                linkedMapOf(neighborId to neighborName, availableId to availableName))
            assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
            awaitFrame(decor, "two offers discovered in their original catalog order") {
                !owner.state.value.busy && owner.state.value.snapshot.available.map { it.id } == listOf(neighborId, availableId)
            }
            catalogMutations = provider.mutations
            awaitSetup("catalog insertion retains the original selected dialog and mode") { root ->
                !dialogTexts(root).contains(neighborName) &&
                    modeSelected(root, SyncMode.ReceiveOnly)
            }
            assertNoPickerEffect()
            revealCatalog("Cancel", inSetupDialog = true)
            assertSelectedHeader()
            val shownDialog = org.robolectric.shadows.ShadowDialog.getShownDialogs().single { candidate ->
                candidate.isShowing && contextOwns(candidate.context, activity) && candidate.window?.decorView?.let { view ->
                    roots(view).any { dialogTexts(it).contains("Choose local folder") }
                } == true
            }
            (shownDialog as androidx.activity.OnBackPressedDispatcherOwner).onBackPressedDispatcher.onBackPressed()
            assertDismissedToExactLauncher("Back returns to the same folder after catalog insertion")
            assertEquals(listOf(neighborId, availableId), owner.state.value.snapshot.available.map { it.id })
            assertEquals("[]", prefs.getString("sets", null))
            assertEquals(backups.toString(), prefs.getString("retained_backups", null))
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
            assertEquals("Presentation actions do not mutate resources", catalogMutations, provider.mutations)

            // A configured row precedes quiet history; no sync is started for this synthetic tree.
            val configuredId = "c".repeat(32)
            val configuredName = "Research notes kept on this device"
            val configured = JSONObject().put("id", configuredId).put("name", configuredName)
                .put("tree_uri", "content://test.documents/tree/root")
                .put("group_ids", JSONArray()).put("account_id", TEST_SYNC_ACCOUNT)
                .put("enabled", false).put("mode", SyncMode.ReceiveOnly.wireName)
                .put("last_sync_ms", 123456789L).put("last_conflict_count", 2).put("last_conflict_ms", 123456789L)
            provider.availableResources = JSONArray()
            provider.groups = JSONArray()
            assertTrue(prefs.edit().putString("sets", JSONArray().put(configured).toString()).commit())
            val configuredSet = SyncRepository(application).sets().single()
            val zeroResult = SyncLocalResultCodec.encode(configuredSet, SyncReport(0, 0, 0),
                123456789L, "historical-owner")
            assertTrue(prefs.edit().putString(LOCAL_RESULT_PREFIX + configuredId, zeroResult).commit())
            assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
            awaitFrame(decor, "configured folder and retained history") {
                val list = roots(decor).singleOrNull()?.let { root -> semanticNodes(root).singleOrNull {
                    it.config.contains(SemanticsActions.ScrollToIndex) && it.config.contains(SemanticsProperties.IndexForKey)
                } }
                val indexForKey = list?.config?.get(SemanticsProperties.IndexForKey)
                !owner.state.value.busy && owner.state.value.snapshot.sets.singleOrNull()?.id == configuredId &&
                    owner.state.value.snapshot.available.isEmpty() && indexForKey != null &&
                    indexForKey("attached:$configuredId") >= 0 && indexForKey("sync-info") >= 0
            }
            val configuredSets = prefs.getString("sets", null)
            val configuredMutations = provider.mutations
            assertEquals(8, SyncRepository(application).lastInfoNotice()?.backupCount)
            assertFalse(catalogTexts().contains("These folders have a local location and saved sync settings."))
            // Observe real LazyColumn keys; virtualization need not retain both items at once.
            val configuredIndex = collectionIndex("attached:$configuredId")
            val historyIndex = collectionIndex("sync-info")
            assertTrue("Quiet history follows the configured folder", configuredIndex < historyIndex)
            collectionItem(configuredIndex)
            val resume = revealCatalog("Resume", configuredCollection = true)
            val configuredRoot = roots(decor).single()
            val configuredTitle = semanticNodes(configuredRoot).single {
                it.config.contains(SemanticsProperties.Text) && it.config[SemanticsProperties.Text].any { text -> text.text == configuredName }
            }
            assertTrue(configuredTitle.positionInRoot.y < resume.positionInRoot.y)
            assertTrue(catalogTexts().contains("Paused on this device"))
            assertFalse("Normal ownership heading stays in details", catalogTexts().contains("This account"))
            assertTrue(catalogTexts().contains("Your linked devices can access this folder."))
            assertTrue(catalogTexts().contains("Not shared with a group"))
            assertTrue(requireNotNull(resume.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "configured action keeps actual focus") {
                clickable(roots(decor).single(), "Resume")?.let { it.id == resume.id && isFocused(it) } == true
            }
            revealCatalog("Resume", configuredCollection = true)
            saveImage(output, "$name-configured-folder-actions.png", decor)
            val resultTime = java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                java.text.DateFormat.SHORT, activity.resources.configuration.locales[0]).format(java.util.Date(123456789L))
            revealCatalog("Last local sync: $resultTime", configuredCollection = true)
            val zeroSummary = "No changes in the last sync."
            val zeroNode = revealCatalog(zeroSummary, configuredCollection = true)
            val zeroLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
            assertTrue(requireNotNull(zeroNode.config[SemanticsActions.GetTextLayoutResult].action).invoke(zeroLayouts))
            val zeroLayout = zeroLayouts.single()
            assertEquals(zeroSummary, zeroLayout.layoutInput.text.text)
            assertFalse(zeroLayout.didOverflowHeight)
            assertFalse(zeroLayout.multiParagraph.didExceedMaxLines)
            assertEquals(zeroSummary.length, zeroLayout.getLineEnd(zeroLayout.lineCount - 1))
            for (line in 0 until zeroLayout.lineCount) assertFalse(zeroLayout.isLineEllipsized(line))
            assertTrue(catalogTexts().contains("Last conflict resolution: $resultTime\n2 conflicts resolved automatically."))
            saveImage(output, "$name-configured-zero-result.png", decor)
            val settings = revealCatalog("Details & sharing", configuredCollection = true)
            assertTrue(requireNotNull(settings.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "configured settings owns focus") {
                clickable(roots(decor).single(), "Details & sharing")?.let { it.id == settings.id && isFocused(it) } == true
            }
            assertTrue(requireNotNull(settings.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "normal ownership is available in expanded details") {
                catalogTexts().contains("This account") &&
                    clickable(roots(decor).single(), "Hide details & sharing")?.let {
                        it.id == settings.id && isFocused(it)
                    } == true
            }
            val sharing = revealCatalog("Manage sharing", configuredCollection = true)
            val modeBeforeRefresh = requireNotNull(clickable(roots(decor).single(), "Sync mode: ${configuredSet.mode.label}"))
            val fullLocation = semanticNodes(roots(decor).single()).single { node ->
                node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any {
                    it.text == "Folder URI: ${configuredSet.treeUri}"
                }
            }
            assertTrue("Sharing is the first expanded action, before location and mode",
                sharing.positionInRoot.y < fullLocation.positionInRoot.y &&
                    sharing.positionInRoot.y < modeBeforeRefresh.positionInRoot.y)
            assertTrue(sharing.touchBoundsInRoot.height >= 48f * activity.resources.displayMetrics.density)
            saveImage(output, "$name-configured-sharing-first.png", decor)
            assertTrue(catalogTexts().contains("Your linked devices can access this folder."))
            assertTrue(catalogTexts().contains("Not shared with a group"))
            provider.groups = JSONArray().put(JSONObject().put("id", "new-group").put("name", "New group")
                .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin")))
                .put("resources", JSONArray()))
            assertTrue(owner.submit(SyncForegroundAction.RefreshSharing))
            awaitFrame(decor, "group refresh keeps disclosure focus and detail slots") {
                !owner.state.value.busy && owner.state.value.snapshot.groups.any { it.id == "new-group" } &&
                    clickable(roots(decor).single(), "Hide details & sharing")?.let {
                        it.id == settings.id && isFocused(it)
                    } == true &&
                    clickable(roots(decor).single(), "Manage sharing")?.id == sharing.id &&
                    clickable(roots(decor).single(), "Sync mode: ${configuredSet.mode.label}")?.id == modeBeforeRefresh.id
            }
            assertEquals(configuredSets, prefs.getString("sets", null))
            assertEquals(zeroResult, prefs.getString(LOCAL_RESULT_PREFIX + configuredId, null))
            assertEquals(configuredMutations, provider.mutations)
            val hideSettings = revealCatalog("Hide details & sharing", configuredCollection = true)
            assertTrue(requireNotNull(hideSettings.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "configured settings collapses with its original focus") {
                !catalogTexts().contains("This account") &&
                    clickable(roots(decor).single(), "Details & sharing")?.let {
                        it.id == settings.id && isFocused(it)
                    } == true
            }
            collectionItem(collectionIndex("sync-info"))
            val history = revealCatalog("Show backup details", configuredCollection = true)
            assertEquals("Collapsed", history.config[SemanticsProperties.StateDescription])
            assertTrue(requireNotNull(history.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(decor, "backup disclosure focus") {
                clickable(roots(decor).single(), "Show backup details")?.let { it.id == history.id && isFocused(it) } == true
            }
            assertTrue(requireNotNull(history.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "same backup disclosure expands") {
                roots(decor).singleOrNull()?.let { root ->
                    clickable(root, "Hide backup details")?.let { it.id == history.id && isFocused(it) } == true &&
                        backupDetailsRendered(root)
                } == true
            }
            val hideHistory = revealCatalog("Hide backup details", configuredCollection = true)
            saveImage(output, "$name-configured-backup-details.png", decor)
            assertTrue(requireNotNull(hideHistory.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "backup disclosure returns to same focused control") {
                clickable(roots(decor).single(), "Show backup details")?.let { it.id == history.id && isFocused(it) } == true
            }
            revealCatalog("Show backup details", configuredCollection = true)

            // A recovery warning is not reclassified as history, even with the same saved backups.
            val warning = "Folder access needs review."
            assertTrue(prefs.edit().putString("last_info", warning).commit())
            collectionItem(0)
            awaitFrame(decor, "ordinary recovery warning retains priority") {
                catalogTexts().any { it.startsWith(warning) }
            }
            assertNull(SyncRepository(application).lastInfoNotice()?.backupCount)
            val warningIndex = collectionIndex("sync-info")
            assertTrue("Recovery warning precedes the configured folder", warningIndex < collectionIndex("attached:$configuredId"))
            collectionItem(warningIndex)
            awaitFrame(decor, "complete leading recovery warning is visible") {
                val node = semanticNodes(roots(decor).single()).singleOrNull {
                    it.config.contains(SemanticsProperties.Text) && it.config[SemanticsProperties.Text].any { text -> text.text.startsWith(warning) }
                } ?: return@awaitFrame false
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                if (!node.config.contains(SemanticsActions.GetTextLayoutResult) ||
                    node.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts) != true) return@awaitFrame false
                val layout = layouts.single()
                val lastLine = layout.getLineForOffset(warning.lastIndex)
                val viewport = collection().boundsInRoot
                val top = node.positionInRoot.y + layout.getLineTop(0)
                val bottom = node.positionInRoot.y + layout.getLineBottom(lastLine)
                assertEquals(warning, layout.layoutInput.text.text.take(warning.length))
                top >= viewport.top - .5f && bottom <= viewport.bottom + .5f &&
                    (0..lastLine).all { !layout.isLineEllipsized(it) && layout.getLineLeft(it) >= -.5f &&
                        layout.getLineRight(it) <= node.size.width + .5f }
            }
            assertEquals(configuredSets, prefs.getString("sets", null))
            assertEquals(backups.toString(), prefs.getString("retained_backups", null))
            assertEquals(configuredMutations, provider.mutations)
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                controller.pause().stop().destroy()
                WorkManager.getInstance(application).cancelUniqueWork("centeralsync")
                    .result.get(5, TimeUnit.SECONDS)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            } catch (cleanupFailure: Throwable) {
                if (primaryFailure != null) primaryFailure.addSuppressed(cleanupFailure) else throw cleanupFailure
            }
        }
    }

    private fun awaitFrame(decor: View, description: String,
        diagnostics: (() -> String)? = null, tracePhase: ((String) -> Unit)? = null,
        width: Int = 320, height: Int = 480, ready: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        do {
            tracePhase?.invoke("idleFor")
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            // Paused VSync must deliver the window traversal before Compose can be measured.
            if (decor.isAttachedToWindow) {
                tracePhase?.invoke("measure")
                decor.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                tracePhase?.invoke("layout")
                decor.layout(0, 0, width, height)
                tracePhase?.invoke("compose-layout")
                roots(decor).forEach { it.measureAndLayoutForTest() }
                tracePhase?.invoke("readiness")
                if (ready()) { tracePhase?.invoke("complete"); return }
            }
            tracePhase?.invoke("sleep")
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        tracePhase?.invoke("failed")
        val details = diagnostics?.invoke()?.let { "; $it" }.orEmpty()
        fail("Timed out waiting for $description; no geometry result established$details")
    }

    private fun roots(view: View): List<ViewRootForTest> {
        val result = mutableListOf<ViewRootForTest>()
        fun visit(current: View) {
            if (current is ViewRootForTest) result += current
            if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
        }
        visit(view)
        return result
    }

    private fun path(node: SemanticsNode, label: String, clickableOnly: Boolean = true): List<SemanticsNode>? {
        if (node.config.contains(SemanticsProperties.Text) &&
            node.config[SemanticsProperties.Text].any { it.text == label } &&
            (!clickableOnly || node.config.contains(SemanticsActions.OnClick))) return listOf(node)
        for (child in node.children) path(child, label, clickableOnly)?.let { return listOf(node) + it }
        return null
    }

    private fun clickable(root: ViewRootForTest, label: String): SemanticsNode? =
        path(root.semanticsOwner.rootSemanticsNode, label)?.last()
            ?.takeUnless { it.config.contains(SemanticsProperties.Disabled) }

    private fun semanticNodes(root: ViewRootForTest): List<SemanticsNode> = buildList {
        fun visit(node: SemanticsNode) {
            add(node)
            node.children.forEach(::visit)
        }
        visit(root.semanticsOwner.rootSemanticsNode)
    }

    private fun folderFab(root: ViewRootForTest): SemanticsNode? =
        semanticNodes(root).filter { node ->
            node.config.contains(SemanticsProperties.ContentDescription) &&
                node.config[SemanticsProperties.ContentDescription] == listOf("Add folder") &&
                node.config.contains(SemanticsProperties.Role) &&
                node.config[SemanticsProperties.Role] == Role.Button &&
                node.config.contains(SemanticsActions.OnClick)
        }.singleOrNull()?.takeIf { node ->
            !node.config.contains(SemanticsProperties.Disabled) &&
                node.config[SemanticsActions.OnClick].action != null
        }

    private fun backupDetailsRendered(root: ViewRootForTest): Boolean {
        val texts = semanticNodes(root).filter { it.config.contains(SemanticsProperties.Text) }
            .flatMap { it.config[SemanticsProperties.Text] }.map { it.text }
        return (0 until 8).all { index ->
            texts.any { text ->
                text.contains("Original location: notes/project-$index/review-and-restoration-details.txt") &&
                    text.contains("Retained backup name: .centeralsync-backup-render-$index")
            }
        }
    }

    private fun scrollPath(root: ViewRootForTest): SemanticsNode =
        requireNotNull(path(root.semanticsOwner.rootSemanticsNode, "Add a folder"))
            .asReversed().first {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                    it.config.contains(SemanticsActions.ScrollBy)
            }

    private fun saveImage(output: File?, name: String, decor: View) {
        val bitmap = Bitmap.createBitmap(decor.width, decor.height, Bitmap.Config.ARGB_8888)
        try {
            decor.draw(Canvas(bitmap))
            val pixels = IntArray(bitmap.width * bitmap.height)
            bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
            assertTrue("Actual rendering must not be a blank bitmap", pixels.toSet().size > 1)
            if (output != null) {
                Files.newOutputStream(File(output, name).toPath(), CREATE_NEW, WRITE).use {
                    assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                }
            }
        } finally { bitmap.recycle() }
    }

    private fun rectangle(rect: Rect): JSONObject = JSONObject()
        .put("left", rect.left).put("top", rect.top).put("right", rect.right).put("bottom", rect.bottom)

    private fun assertValidVisible(rect: Rect, width: Int, height: Int) {
        assertTrue(rect.left.isFinite() && rect.top.isFinite() && rect.right.isFinite() && rect.bottom.isFinite())
        assertTrue("Empty target: $rect", rect.width > 0f && rect.height > 0f)
        assertTrue("Target is clipped: $rect in ${width}x$height",
            rect.left >= -0.5f && rect.top >= -0.5f && rect.right <= width + 0.5f && rect.bottom <= height + 0.5f)
    }

    private fun intersects(a: Rect, b: Rect): Boolean =
        maxOf(a.left, b.left) < minOf(a.right, b.right) &&
            maxOf(a.top, b.top) < minOf(a.bottom, b.bottom)
}

