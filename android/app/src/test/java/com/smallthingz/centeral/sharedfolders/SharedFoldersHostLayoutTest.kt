package com.smallthingz.centeral.sharedfolders

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.InputModeManager
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.unit.Density
import com.smallthingz.centeral.CenteralTheme
import com.smallthingz.centeral.OwnedComposeFixture
import com.smallthingz.centeral.ThemeMode
import com.smallthingz.centeral.transfer.FileTransfersWorkspace
import com.smallthingz.centeral.transfer.FilesPane
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
import com.smallthingz.centeral.transfer.LocalFilesTabInputEpoch
import com.smallthingz.centeral.transfer.OwnedTransferRuntimeFixture
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.time.Duration
import java.util.concurrent.TimeUnit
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
import org.robolectric.shadows.ShadowWindowManagerGlobal
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w960dp-h720dp-land-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFoldersHostLayoutTest {
    @Test fun actualFilesHostPreservesTabsDefaultAndOriginalCleanupRoute() {
        val owner = SharedFoldersOwner("account-original", 4, "device-original", "provider-original", "centeral", "runtime-original")
        val context = SharedFoldersContext(owner, 7)
        val export = SharedFolderExport(owner.accountId, owner.deviceId, owner.appId, "photos", 2, "resource-original")
        val row = SharedFolderRow(export, "Photos", "This device", "Family", SharedFolderOwnerState.Sharing)
        val ui = SharedFoldersSnapshot(context, owner, SharedFoldersPage.Overview(
            SharedFolderListing.Ready(listOf(row)), SharedFolderListing.Ready(emptyList())), SharedFoldersAvailability.Ready)
        val actions = mutableListOf<SharedFoldersIntent>()
        val bound = object : SharedFoldersHostBinding {
            override val state = mutableStateOf(SharedFoldersHostState(ui))
            override fun dispatch(intent: SharedFoldersIntent) { actions += intent }
        }
        val host = mutableStateOf<SharedFoldersHostBinding?>(null)
        val coldRecovery = mutableStateOf<SharedFoldersColdRecovery?>(null)
        val noticeTheme = mutableStateOf(ThemeMode.Light)
        val noticeFontScale = mutableStateOf(1f)
        val requested = mutableStateOf<FilesPane?>(null)
        val epoch = FilesTabInputEpoch()
        val visible = mutableListOf<Boolean>()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val composition = OwnedComposeFixture(controller.get(), "Shared folders host")
        val transfers = OwnedTransferRuntimeFixture(RuntimeEnvironment.getApplication())
        val previousTouch = ShadowWindowManagerGlobal.getInTouchMode()
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        var compose: ComposeView? = null
        var composedRecovery: SharedFoldersColdRecovery? = null
        var compositionUpdates = 0
        var primaryFailure: Throwable? = null
        var measuredWidth = 960
        var measuredHeight = 720
        fun windows(): List<View> = listOf(controller.get().window.decorView) +
            org.robolectric.shadows.ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
        fun rootViews(): List<ViewRootForTest> = buildList {
            fun visit(view: View) { if (view is ViewRootForTest) add(view); if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) } }
            windows().forEach(::visit)
        }
        fun nodes(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            rootViews().forEach { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        fun has(node: SemanticsNode, value: String) = node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == value }
        fun button(label: String) = nodes().single { has(it, label) && it.config.contains(SemanticsActions.OnClick) }
        fun tab(label: String) = nodes().single { has(it, label) && it.config.contains(SemanticsProperties.Selected) }
        fun focused(node: SemanticsNode) = node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]
        fun frame(label: String, onFailure: ((Throwable?) -> Unit)? = null, ready: () -> Boolean) {
            val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var lastReadyException: Throwable? = null
            do {
                Snapshot.sendApplyNotifications(); shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                windows().forEach { decor ->
                    decor.measure(View.MeasureSpec.makeMeasureSpec(measuredWidth, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(measuredHeight, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, measuredWidth, measuredHeight)
                }
                rootViews().forEach { it.measureAndLayoutForTest() }
                if (runCatching(ready).onFailure { lastReadyException = it }.getOrDefault(false)) return
                Thread.sleep(2)
            } while (System.nanoTime() < end)
            runCatching { onFailure?.invoke(lastReadyException) }.onFailure {
                println("NOTICE_FAILURE_RECORD_ERROR ${it.javaClass.name}: ${it.message?.take(300)}")
            }
            val rendered = runCatching { nodes().filter { it.config.contains(SemanticsProperties.Text) }.take(16).map {
                "id=${it.id},text=${it.config[SemanticsProperties.Text].joinToString { text -> text.text }.take(160)}," +
                    "bounds=${it.boundsInRoot}"
            } }.getOrElse { listOf("semanticsFailure=${it.javaClass.simpleName}") }
            fail("Shared folders host did not settle: $label; requestedRecovery=${coldRecovery.value != null}," +
                "composedRecovery=${composedRecovery != null},sameRecovery=${composedRecovery === coldRecovery.value}," +
                "compositionUpdates=$compositionUpdates,requestedPane=${requested.value},visibility=${visible.takeLast(4)}; " +
                "${composition.diagnostics()}; rendered=$rendered; " +
                "lastPredicateFailure=${lastReadyException?.javaClass?.simpleName}:${lastReadyException?.message?.take(240)}")
        }
        try {
            transfers.acquire()
            instrumentation.setInTouchMode(false)
            ShadowChoreographer.setPaused(true); ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            controller.setup().visible()
            compose = ComposeView(controller.get()).apply {
                composition.install(this)
                setContent {
                    val baseDensity = LocalDensity.current
                    val recovery = coldRecovery.value
                    SideEffect { composedRecovery = recovery; compositionUpdates++ }
                    CompositionLocalProvider(LocalSharedFoldersHost provides host.value, LocalFilesTabInputEpoch provides epoch,
                        LocalDensity provides Density(baseDensity.density, noticeFontScale.value)) {
                        CenteralTheme(noticeTheme.value) { Surface(Modifier.fillMaxSize()) {
                            FileTransfersWorkspace(accountName = { it }, deviceName = { it.deviceId },
                                folderSync = { controls -> Column { controls?.invoke(); Text("Original Folder sync body") } },
                                appFolders = { Text("Original App folders body") }, onOpenDevices = {}, onOpenPeople = {},
                                requestedPane = requested.value, onPaneOpened = { requested.value = null },
                                onFolderSyncVisibilityChanged = { visible += it }, coldRecovery = recovery)
                        } }
                    }
                }
            }
            controller.get().setContentView(compose)
            frame("default Folder sync") { tab("Folder sync").config[SemanticsProperties.Selected] && visible.lastOrNull() == true }
            val labels = listOf("Folder sync", "Send files", "App folders")
            val originalIds = labels.associateWith { tab(it).id }
            assertTrue(nodes().none { has(it, "Shared folders") })
            // Historical records remain inspectable without a live host, owner or cleanup callback.
            coldRecovery.value = SharedFoldersColdRecovery(true, listOf(
                SharedFoldersColdIssue(com.smallthingz.centeral.livefolder.SafCopyColdKind.Requester,
                    com.smallthingz.centeral.livefolder.SafCopyColdReason.Unreadable, 1,
                    com.smallthingz.centeral.livefolder.SafCopyColdDiagnostic(com.smallthingz.centeral.livefolder.SafCopyColdScope.Inventory,
                        com.smallthingz.centeral.livefolder.SafCopyColdStage.Startup, com.smallthingz.centeral.livefolder.SafCopyColdFailure.SecurityRefused)),
                SharedFoldersColdIssue(com.smallthingz.centeral.livefolder.SafCopyColdKind.Requester,
                    com.smallthingz.centeral.livefolder.SafCopyColdReason.Unsettled, 1),
                SharedFoldersColdIssue(com.smallthingz.centeral.livefolder.SafCopyColdKind.Copy,
                    com.smallthingz.centeral.livefolder.SafCopyColdReason.UncertainWrite, 1)))
            frame("cold inspection entry without Shared folders route") {
                nodes().any { has(it, "View recovery details") } && nodes().none { has(it, "Shared folders") }
            }
            assertNull(sharedFoldersRoute(host.value, null))
            val retainedColdRecovery = coldRecovery.value
            assertTrue(checkNotNull(tab("Send files").config[SemanticsActions.OnClick].action).invoke())
            frame("secondary recovery is reachable on Send without a Shared folders route") {
                tab("Send files").config[SemanticsProperties.Selected] &&
                    nodes().none { has(it, "Shared folders") } && nodes().any { has(it, "View recovery details") }
            }
            val recoveryActionId = button("View recovery details").id
            controller.windowFocusChanged(true)
            val noticeInput = ReflectionHelpers.callInstanceMethod<InputModeManager>(rootViews().single(), "getInputModeManager")
            assertTrue(noticeInput.requestInputMode(InputMode.Keyboard))
            measuredWidth = 320; measuredHeight = 480
            for (theme in listOf(ThemeMode.Light, ThemeMode.Dark)) for (fontScale in listOf(1f, 2f)) {
                noticeTheme.value = theme; noticeFontScale.value = fontScale
                val noticeReadiness = mutableListOf<String>()
                frame("compact recovery notice $theme font $fontScale stays readable below tabs", onFailure = { exception ->
                    println("NOTICE_READINESS_LAST theme=$theme fontScale=$fontScale viewport=${measuredWidth}x$measuredHeight")
                    noticeReadiness.take(24).forEach { println("NOTICE_READINESS $it") }
                    println("NOTICE_READY_EXCEPTION ${exception?.javaClass?.name}: ${exception?.message?.take(300)}")
                    exception?.stackTrace?.take(6)?.forEach { println("NOTICE_READY_EXCEPTION_AT $it") }
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val bitmap = Bitmap.createBitmap(measuredWidth, measuredHeight, Bitmap.Config.ARGB_8888)
                        try {
                            controller.get().window.decorView.draw(Canvas(bitmap))
                            val file = "shared-folders-cold-notice-${theme.name.lowercase()}-font-${fontScale.toInt()}-320x480-failure.png"
                            Files.newOutputStream(Path.of(directory).resolve(file), StandardOpenOption.CREATE_NEW).use {
                                check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }) {
                    noticeReadiness.clear()
                    val currentNodes = nodes()
                    val warningMatches = currentNodes.filter { has(it, "Shared folders · New copies paused") }
                    val actionMatches = currentNodes.filter { has(it, "View recovery details") && it.config.contains(SemanticsActions.OnClick) }
                    val tabMatches = currentNodes.filter { has(it, "Folder sync") && it.config.contains(SemanticsProperties.Selected) }
                    noticeReadiness += "matches warning=${warningMatches.size} action=${actionMatches.size} tab=${tabMatches.size}"
                    val warning = warningMatches.single()
                    val action = actionMatches.single()
                    val oneNoticeAction = warning.id == action.id &&
                        action.config.contains(SemanticsProperties.Role) &&
                        action.config[SemanticsProperties.Role] == androidx.compose.ui.semantics.Role.Button
                    val textBoxes = mutableListOf<androidx.compose.ui.geometry.Rect>()
                    val unmerged = mutableListOf<SemanticsNode>()
                    fun visitText(node: SemanticsNode) { unmerged += node; node.children.forEach(::visitText) }
                    rootViews().forEach { visitText(it.semanticsOwner.unmergedRootSemanticsNode) }
                    fun inside(box: androidx.compose.ui.geometry.Rect, viewport: androidx.compose.ui.geometry.Rect) =
                        box.width > 0f && box.height > 0f && box.left >= viewport.left - 0.5f &&
                            box.right <= viewport.right + 0.5f && box.top >= viewport.top - 0.5f && box.bottom <= viewport.bottom + 0.5f
                    val fullText = listOf("Shared folders · New copies paused", "View recovery details").map { label ->
                        val matches = unmerged.filter { has(it, label) && it.config.contains(SemanticsActions.GetTextLayoutResult) }
                        noticeReadiness += "text=$label unmergedMatches=${matches.size}"
                        val node = matches.single()
                        val bounds = androidx.compose.ui.geometry.Rect(node.positionInRoot,
                            androidx.compose.ui.geometry.Size(node.size.width.toFloat(), node.size.height.toFloat()))
                        textBoxes += bounds
                        val viewport = androidx.compose.ui.geometry.Rect(0f, 0f, 320f, 480f)
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        val read = node.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts)
                        noticeReadiness += "node=${node.id} layoutRead=$read count=${layouts.size} rawTextBounds=$bounds"
                        val layout = layouts.single()
                        noticeReadiness += "fontScale=${layout.layoutInput.density.fontScale} size=${layout.size} paragraph=${layout.multiParagraph.width}x${layout.multiParagraph.height} overflowWidth=${layout.didOverflowWidth} overflowHeight=${layout.didOverflowHeight} exceededLines=${layout.multiParagraph.didExceedMaxLines} lineCount=${layout.lineCount}"
                        val lineFits = (0 until layout.lineCount).map { line ->
                            val glyphs = androidx.compose.ui.geometry.Rect(
                                node.positionInRoot.x + layout.getLineLeft(line), node.positionInRoot.y + layout.getLineTop(line),
                                node.positionInRoot.x + layout.getLineRight(line), node.positionInRoot.y + layout.getLineBottom(line))
                            val fits = !layout.isLineEllipsized(line) && inside(glyphs, bounds) && inside(glyphs, viewport)
                            if (line < 4) noticeReadiness += "line=$line start=${layout.getLineStart(line)} end=${layout.getLineEnd(line)} visibleEnd=${layout.getLineEnd(line, visibleEnd = true)} ellipsis=${layout.isLineEllipsized(line)} glyphs=$glyphs fits=$fits"
                            fits
                        }.all { it }
                        // Reuse the accepted device-search oracle: paragraph allocation can exceed
                        // wrap-content width while all text lines fit. Check actual lines and content.
                        val fits = read == true && layout.layoutInput.text.text == label &&
                            layout.layoutInput.density.fontScale == fontScale && !layout.didOverflowHeight &&
                            !layout.multiParagraph.didExceedMaxLines && layout.lineCount > 0 &&
                            layout.getLineStart(0) == 0 &&
                            layout.getLineEnd(layout.lineCount - 1, visibleEnd = false) == label.length &&
                            layout.getLineEnd(layout.lineCount - 1, visibleEnd = true) == label.trimEnd().length &&
                            inside(bounds, viewport) && lineFits
                        noticeReadiness += "text=$label fullContentAndLinesFit=$fits"
                        fits
                    }.all { it }
                    val boxes = textBoxes
                    val actionBounds = androidx.compose.ui.geometry.Rect(action.positionInRoot,
                        androidx.compose.ui.geometry.Size(action.size.width.toFloat(), action.size.height.toFloat()))
                    noticeReadiness += "rawBoxes=$boxes fullText=$fullText"
                    val boxesFit = boxes.all { it.width > 0 && it.height > 0 && it.left >= 0 && it.right <= 320 && it.top >= 0 && it.bottom <= 480 }
                    val warningAboveAction = boxes[0].bottom <= boxes[1].top
                    val actionMinimum = actionBounds.width >= 48 && actionBounds.height >= 48 &&
                        inside(action.touchBoundsInRoot, androidx.compose.ui.geometry.Rect(0f, 0f, 320f, 480f)) &&
                        boxes.all { inside(it, actionBounds) }
                    val actionEnabled = !action.config.contains(SemanticsProperties.Disabled)
                    noticeReadiness += "boxesFit=$boxesFit warningAboveAction=$warningAboveAction actionMinimum=$actionMinimum actionEnabled=$actionEnabled"
                    val tabBounds = labels.map { tab(it).boundsInRoot }
                    val tabsAbove = tabBounds.all { it.top >= 0 && it.bottom <= actionBounds.top }
                    noticeReadiness += "tabBounds=$tabBounds tabsAbove=$tabsAbove"
                    fullText && boxesFit && warningAboveAction && oneNoticeAction && actionMinimum && actionEnabled && tabsAbove
                }
                println("NOTICE_READINESS_SUCCESS theme=$theme fontScale=$fontScale viewport=${measuredWidth}x$measuredHeight")
                noticeReadiness.take(24).forEach { println("NOTICE_READINESS $it") }
                assertTrue(checkNotNull(button("View recovery details").config[SemanticsActions.RequestFocus].action).invoke())
                frame("recovery action receives keyboard focus") { focused(button("View recovery details")) }
                assertSame(retainedColdRecovery, coldRecovery.value)
                assertTrue(actions.isEmpty())
                assertTrue(tab("Send files").config[SemanticsProperties.Selected])
                assertEquals(recoveryActionId, button("View recovery details").id)
                var noticePrior: IntArray? = null; var noticeStable = 0
                frame("stable compact recovery notice $theme font $fontScale") {
                    val bitmap = Bitmap.createBitmap(320, 480, Bitmap.Config.ARGB_8888)
                    val pixels = IntArray(320 * 480)
                    try { controller.get().window.decorView.draw(Canvas(bitmap)); bitmap.getPixels(pixels, 0, 320, 0, 0, 320, 480) }
                    finally { bitmap.recycle() }
                    noticeStable = if (noticePrior?.contentEquals(pixels) == true) noticeStable + 1 else 1
                    noticePrior = pixels; noticeStable >= 3
                }
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val bitmap = Bitmap.createBitmap(320, 480, Bitmap.Config.ARGB_8888)
                    try {
                        controller.get().window.decorView.draw(Canvas(bitmap))
                        val file = "shared-folders-cold-notice-${theme.name.lowercase()}-font-${fontScale.toInt()}-320x480.png"
                        Files.newOutputStream(Path.of(directory).resolve(file), StandardOpenOption.CREATE_NEW).use {
                            assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                        }
                    } finally { bitmap.recycle() }
                }
            }
            noticeTheme.value = ThemeMode.Light; noticeFontScale.value = 1f
            measuredWidth = 960; measuredHeight = 720
            frame("restore original host geometry before existing recovery dialog checks") {
                windows().size == 1 && controller.get().window.decorView.width == 960 &&
                    controller.get().window.decorView.height == 720 && button("View recovery details").boundsInRoot.bottom <= 720
            }
            assertTrue(checkNotNull(button("View recovery details").config[SemanticsActions.RequestFocus].action).invoke())
            frame("secondary recovery keyboard action before Enter") { focused(button("View recovery details")) }
            assertTrue(epoch.dispatchKey { controller.get().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)) })
            assertTrue(epoch.dispatchKey { controller.get().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)) })
            frame("read-only historical record details") { nodes().any { has(it, "Shared folders status") } }
            val retainedDialog = windows().last()
            // Presentation changes must neither replace the remembered dialog nor require a host.
            for (pane in listOf(FilesPane.AppFolders, FilesPane.FolderSync, FilesPane.SendFiles)) {
                requested.value = pane
                val label = when (pane) {
                    FilesPane.AppFolders -> "App folders"
                    FilesPane.FolderSync -> "Folder sync"
                    else -> "Send files"
                }
                frame("same recovery dialog survives $label presentation") {
                    requested.value == null && tab(label).config[SemanticsProperties.Selected] &&
                        windows().last() === retainedDialog && nodes().any { has(it, "Shared folders status") } &&
                        button("View recovery details").id == recoveryActionId
                }
                assertSame(retainedColdRecovery, coldRecovery.value)
                assertNull(sharedFoldersRoute(host.value, null))
                assertTrue(actions.isEmpty())
            }
            for (text in listOf("Browsing shared folders and starting new copies are paused.",
                "Folder sync and Send files show their own status.",
                "Saved-record check · 1 reported issue · Access to saved records was denied",
                "Browsing · 1 reported issue · Cleanup is not confirmed",
                "Copy attempt · 1 reported issue · Record update is incomplete or uncertain",
                "Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged.")) {
                assertTrue(text, nodes().any { has(it, text) })
            }
            assertTrue(nodes().none { has(it, "Finish cleanup") || has(it, "Check copy status") || has(it, "Saved") })
            assertTrue(actions.isEmpty())
            assertFalse(visible.last()) // Inspection does not admit Folder sync or a Shared folders host on Send.
            val close = button("Close")
            assertFalse(close.config.contains(SemanticsProperties.Disabled))
            assertTrue(close.boundsInRoot.top >= 0 && close.boundsInRoot.bottom <= 720)
            val scrolling = nodes().single { it.config.contains(SemanticsActions.ScrollBy) &&
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                it.children.any { child -> has(child, "Browsing shared folders and starting new copies are paused.") } }
            val diagnosis = "Saved-record check · 1 reported issue · Access to saved records was denied"
            frame("aggregate check is understandable and fully visible without a file identity") {
                val node = nodes().single { has(it, diagnosis) }
                val viewport = nodes().single { it.id == scrolling.id }.boundsInRoot
                val raw = androidx.compose.ui.geometry.Rect(node.positionInRoot, androidx.compose.ui.geometry.Size(node.size.width.toFloat(), node.size.height.toFloat()))
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                node.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts) == true && layouts.singleOrNull()?.let {
                    it.layoutInput.text.text == diagnosis && it.lineCount > 0 &&
                        it.getLineEnd(it.lineCount - 1, visibleEnd = true) == diagnosis.length &&
                        (0 until it.lineCount).none(it::isLineEllipsized)
                } == true && raw.width > 0 && raw.height > 0 && raw.left >= viewport.left && raw.right <= viewport.right &&
                    raw.top >= viewport.top && raw.bottom <= viewport.bottom
            }
            assertTrue(nodes().none { has(it, "SecurityException") || has(it, "RecordOpen") || has(it, "content://private/document") })
            assertTrue(checkNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, 10000f))
            frame("last explanation reachable above fixed Close") {
                val end = nodes().single { has(it, "Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged.") }.boundsInRoot
                val viewport = nodes().single { it.id == scrolling.id }.boundsInRoot
                end.top >= viewport.top && end.bottom <= viewport.bottom
            }
            assertTrue(checkNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, -10000f))
            frame("return to explanation start") {
                nodes().single { it.id == scrolling.id }.config[SemanticsProperties.VerticalScrollAxisRange].value() == 0f
            }
            var coldPrior: IntArray? = null; var coldStable = 0
            frame("stable cold record explanation") {
                val dialog = windows().last()
                val bitmap = Bitmap.createBitmap(dialog.width, dialog.height, Bitmap.Config.ARGB_8888)
                val pixels = IntArray(dialog.width * dialog.height)
                try { dialog.draw(Canvas(bitmap)); bitmap.getPixels(pixels, 0, dialog.width, 0, 0, dialog.width, dialog.height) }
                finally { bitmap.recycle() }
                coldStable = if (coldPrior?.contentEquals(pixels) == true) coldStable + 1 else 1
                coldPrior = pixels; coldStable >= 3
            }
            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                val dialog = windows().last()
                val bitmap = Bitmap.createBitmap(dialog.width, dialog.height, Bitmap.Config.ARGB_8888)
                try {
                    dialog.draw(Canvas(bitmap))
                    Files.newOutputStream(Path.of(directory).resolve("shared-folders-cold-record-details-landscape.png"), StandardOpenOption.CREATE_NEW).use {
                        assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { bitmap.recycle() }
            }
            // Measured compact viewport only; the original landscape resource configuration is
            // unchanged. Restore measurement before all existing host-route/focus assertions.
            measuredWidth = 360; measuredHeight = 480
            frame("compact read-only dialog has a real scroll viewport and fixed Close") {
                val viewport = nodes().single { it.id == scrolling.id }
                val closeBounds = button("Close").boundsInRoot
                windows().last().width == 360 && windows().last().height == 480 &&
                    viewport.boundsInRoot.height > 0 &&
                    viewport.config[SemanticsProperties.VerticalScrollAxisRange].maxValue() > 0f &&
                    closeBounds.left >= 0 && closeBounds.right <= 360 &&
                    closeBounds.top >= 0 && closeBounds.bottom <= 480 && closeBounds.height > 0 &&
                    viewport.boundsInRoot.bottom <= closeBounds.top
            }
            val compactClose = button("Close").boundsInRoot
            assertFalse(button("Close").config.contains(SemanticsProperties.Disabled))
            assertTrue(checkNotNull(nodes().single { it.id == scrolling.id }.config[SemanticsActions.ScrollBy].action).invoke(0f, 10000f))
            frame("compact final explanation scrolls fully above unchanged Close") {
                val text = nodes().single { has(it, "Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged.") }
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                val measured = text.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts) == true
                val end = text.boundsInRoot
                val viewport = nodes().single { it.id == scrolling.id }.boundsInRoot
                measured && layouts.singleOrNull()?.let { !it.hasVisualOverflow && it.size.height <= end.height + 1f } == true &&
                    end.top >= viewport.top && end.bottom <= viewport.bottom &&
                    end.left >= viewport.left && end.right <= viewport.right &&
                    button("Close").boundsInRoot == compactClose
            }
            assertTrue(checkNotNull(nodes().single { it.id == scrolling.id }.config[SemanticsActions.ScrollBy].action).invoke(0f, -10000f))
            coldPrior = null; coldStable = 0
            frame("compact explanation start and fixed footer draw stably") {
                val atStart = nodes().single { it.id == scrolling.id }.config[SemanticsProperties.VerticalScrollAxisRange].value() == 0f
                val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                val pixels = IntArray(360 * 480)
                try { windows().last().draw(Canvas(bitmap)); bitmap.getPixels(pixels, 0, 360, 0, 0, 360, 480) }
                finally { bitmap.recycle() }
                coldStable = if (coldPrior?.contentEquals(pixels) == true) coldStable + 1 else 1
                coldPrior = pixels
                atStart && coldStable >= 3 && button("Close").boundsInRoot == compactClose
            }
            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                try {
                    windows().last().draw(Canvas(bitmap))
                    Files.newOutputStream(Path.of(directory).resolve("shared-folders-cold-record-details-measured-compact.png"), StandardOpenOption.CREATE_NEW).use {
                        assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { bitmap.recycle() }
            }
            assertTrue(checkNotNull(button("Close").config[SemanticsActions.OnClick].action).invoke())
            measuredWidth = 960; measuredHeight = 720
            frame("Close restores the same secondary action and Send route", onFailure = { exception ->
                val observedWindows = windows()
                val observedNodes = nodes()
                val recoveryActions = observedNodes.filter { has(it, "View recovery details") && it.config.contains(SemanticsActions.OnClick) }
                val sendTabs = observedNodes.filter { has(it, "Send files") && it.config.contains(SemanticsProperties.Selected) }
                println("CLOSE_RETURN windows=${observedWindows.size} requested=${requested.value} expectedActionId=$recoveryActionId actionMatches=${recoveryActions.size} sendMatches=${sendTabs.size}")
                println("CLOSE_RETURN hostWindowFocus=${controller.get().window.decorView.hasWindowFocus()} hostFocused=${controller.get().window.decorView.isFocused} inputMode=${noticeInput.inputMode} viewport=${measuredWidth}x$measuredHeight")
                observedWindows.take(3).forEachIndexed { index, decor ->
                    println("CLOSE_RETURN window=$index attached=${decor.isAttachedToWindow} windowFocus=${decor.hasWindowFocus()} focused=${decor.isFocused} size=${decor.width}x${decor.height}")
                }
                sendTabs.take(2).forEach { println("CLOSE_RETURN sendId=${it.id} selected=${it.config[SemanticsProperties.Selected]} focused=${focused(it)} bounds=${it.boundsInRoot}") }
                recoveryActions.take(2).forEach { println("CLOSE_RETURN actionId=${it.id} sameId=${it.id == recoveryActionId} focused=${focused(it)} position=${it.positionInRoot} size=${it.size} bounds=${it.boundsInRoot}") }
                observedNodes.filter(::focused).take(12).forEach { println("CLOSE_RETURN focusedId=${it.id} bounds=${it.boundsInRoot}") }
                println("CLOSE_RETURN exception=${exception?.javaClass?.name}: ${exception?.message?.take(300)}")
                exception?.stackTrace?.take(6)?.forEach { println("CLOSE_RETURN exceptionAt=$it") }
            }) {
                windows().size == 1 && tab("Send files").config[SemanticsProperties.Selected] &&
                    button("View recovery details").id == recoveryActionId && focused(button("View recovery details"))
            }
            assertTrue(checkNotNull(tab("Folder sync").config[SemanticsActions.OnClick].action).invoke())
            frame("restore original Folder sync route") { tab("Folder sync").config[SemanticsProperties.Selected] }
            coldRecovery.value = SharedFoldersColdRecovery(true, emptyList())
            frame("failed inventory remains inspectable") { nodes().any { has(it, "View recovery details") } }
            assertTrue(checkNotNull(button("View recovery details").config[SemanticsActions.OnClick].action).invoke())
            frame("unknown inventory does not claim empty or settled") { nodes().any { has(it, "Some saved records could not be checked.") } }
            assertTrue(nodes().none { has(it, "Unfinished records were found.") || has(it, "Finish cleanup") })
            assertTrue(checkNotNull(button("Close").config[SemanticsActions.OnClick].action).invoke())
            coldRecovery.value = null
            frame("presentation removed without action or route admission") { windows().size == 1 && nodes().none { has(it, "View recovery details") } }
            assertTrue(actions.isEmpty())
            assertEquals(originalIds, labels.associateWith { tab(it).id })
            requested.value = FilesPane.SharedFolders
            frame("unavailable requested fourth pane returns to sync") { requested.value == null && tab("Folder sync").config[SemanticsProperties.Selected] }
            // Read-only primitive APIs are not the full usable pane. Do not expose a placeholder tab.
            bound.state.value = bound.state.value.copy(ui = ui.copy(page = SharedFoldersPage.Overview(
                SharedFolderListing.Ready(emptyList()), SharedFolderListing.Ready(emptyList()))), capabilities = setOf(SharedFoldersCapability.Stop))
            host.value = bound
            frame("cleanup-only capability without retained work remains hidden") { nodes().none { has(it, "Shared folders") } }
            bound.state.value = bound.state.value.copy(capabilities = SharedFoldersCapability.entries.toSet())
            frame("complete synthetic bridge exposes explicit tab") { nodes().any { has(it, "Shared folders") && it.config.contains(SemanticsProperties.Selected) } }
            controller.windowFocusChanged(true)
            val manager = ReflectionHelpers.callInstanceMethod<InputModeManager>(rootViews().single(), "getInputModeManager")
            assertTrue(manager.requestInputMode(InputMode.Keyboard))
            frame("owned keyboard window") { controller.get().window.decorView.hasWindowFocus() && manager.inputMode == InputMode.Keyboard }
            coldRecovery.value = retainedColdRecovery
            frame("recovery remains available with the live synthetic route") { nodes().any { has(it, "View recovery details") } }
            val routedRecoveryId = button("View recovery details").id
            for (label in listOf("Shared folders", "App folders", "Folder sync", "Shared folders")) {
                assertTrue(checkNotNull(tab(label).config[SemanticsActions.RequestFocus].action).invoke())
                frame("focus $label") { focused(tab(label)) }
                assertTrue(epoch.dispatchKey { controller.get().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)) })
                assertTrue(epoch.dispatchKey { controller.get().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)) })
                frame("selected $label keeps focus") { tab(label).config[SemanticsProperties.Selected] && focused(tab(label)) }
                assertEquals(originalIds, labels.associateWith { tab(it).id })
                val recoveryAction = button("View recovery details")
                assertEquals(routedRecoveryId, recoveryAction.id)
                assertTrue(recoveryAction.boundsInRoot.top >= nodes().filter {
                    it.config.contains(SemanticsProperties.Selected) && it.config.contains(SemanticsActions.OnClick)
                }.maxOf { it.boundsInRoot.bottom })
                assertTrue(recoveryAction.boundsInRoot.height >= 48)
                assertFalse(recoveryAction.config.contains(SemanticsProperties.Disabled))
                assertSame(retainedColdRecovery, coldRecovery.value)
            }
            coldRecovery.value = null
            frame("restore original cleanup presentation") { nodes().none { has(it, "View recovery details") } }
            // An action establishes retained work and the current binding disappears before another frame.
            bound.state.value = bound.state.value.copy(ui = ui)
            host.value = null
            frame("original cleanup survives binding removal") {
                tab("Shared folders").config[SemanticsProperties.Selected] && button("Share folder...").config.contains(SemanticsProperties.Disabled)
            }
            assertTrue(checkNotNull(button("Stop sharing").config[SemanticsActions.OnClick].action).invoke())
            assertEquals(listOf(SharedFoldersIntent.Stop(context, export)), actions)
            var prior: IntArray? = null; var stable = 0
            frame("stable original cleanup drawing") {
                val bitmap = Bitmap.createBitmap(960, 720, Bitmap.Config.ARGB_8888); val pixels = IntArray(960 * 720)
                try { controller.get().window.decorView.draw(Canvas(bitmap)); bitmap.getPixels(pixels, 0, 960, 0, 0, 960, 720) } finally { bitmap.recycle() }
                stable = if (prior?.contentEquals(pixels) == true) stable + 1 else 1; prior = pixels; stable >= 3
            }
            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                val bitmap = Bitmap.createBitmap(960, 720, Bitmap.Config.ARGB_8888)
                try {
                    controller.get().window.decorView.draw(Canvas(bitmap))
                    Files.newOutputStream(Path.of(directory).resolve("shared-folders-host-original-cleanup-landscape.png"), StandardOpenOption.CREATE_NEW).use {
                        assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { bitmap.recycle() }
            }
            bound.state.value = bound.state.value.copy(ui = ui.copy(page = SharedFoldersPage.Overview(
                SharedFolderListing.Ready(emptyList()), SharedFolderListing.Ready(emptyList()))), capabilities = emptySet())
            frame("settled removed binding returns to original default") { nodes().none { has(it, "Shared folders") } && tab("Folder sync").config[SemanticsProperties.Selected] }
            assertEquals(originalIds, labels.associateWith { tab(it).id })
            assertNull(shadowOf(controller.get()).peekNextStartedActivity())
            assertNull(shadowOf(controller.get()).lastRequestedPermission)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { compose?.disposeComposition() },
                { controller.close() },
                { composition.close() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { transfers.close() },
                { instrumentation.setInTouchMode(previousTouch) },
                { ShadowChoreographer.setPaused(previousPause) },
                { ShadowChoreographer.setFrameDelay(previousDelay) },
            )) try { cleanup() } catch (failure: Throwable) {
                val previous = cleanupFailure
                if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }
}
