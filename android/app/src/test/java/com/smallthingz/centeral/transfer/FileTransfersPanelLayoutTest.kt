package com.smallthingz.centeral.transfer

import android.app.Application
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Surface
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.InputModeManager
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.Density
import com.smallthingz.centeral.CenteralTheme
import com.smallthingz.centeral.OwnedComposeFixture
import com.smallthingz.centeral.ThemeMode
import java.time.Duration
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TestName
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.util.ReflectionHelpers

/** Owned panel pixels and callbacks only: no transfer runtime, service, native account or network. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w360dp-h640dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class FileTransfersPanelLayoutTest {
    @get:Rule val testName = TestName()

    @Test fun folderPaneVisibilityReportsReplacementOwnerAndPendingNavigation() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        val mode = mutableStateOf("sync")
        val requested = mutableStateOf<FilesPane?>(FilesPane.SendFiles)
        val mounted = mutableStateOf(true)
        val first = mutableListOf<Boolean>()
        val replacement = mutableListOf<Boolean>()
        val callback = mutableStateOf<(Boolean) -> Unit>({ first += it })
        var host: ComposeView? = null
        var composition: OwnedComposeFixture? = null
        var primaryFailure: Throwable? = null
        fun pump(description: String, ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            do {
                androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                if (ready()) return
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            fail("Folder visibility composition did not reach $description: " +
                "mode=${mode.value},requested=${requested.value},mounted=${mounted.value}," +
                "first=$first,replacement=$replacement; ${composition?.diagnostics()}")
        }
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            controller.setup().visible()
            composition = OwnedComposeFixture(controller.get(), "Folder visibility")
            host = ComposeView(controller.get()).apply {
                checkNotNull(composition).install(this)
                setContent {
                    if (mounted.value) ReportFolderSyncVisibility(mode.value, requested.value, callback.value)
                }
            }
            controller.get().setContentView(host)
            pump("initial pending Send visibility") { first.isNotEmpty() }
            assertTrue("Pending Send must not admit the saved sync pane", first.none { it })
            requested.value = null
            pump("saved sync pane visible") { first.lastOrNull() == true }
            callback.value = { replacement += it }
            pump("replacement owner receives visible pane") { replacement.lastOrNull() == true }
            assertEquals("Same mounted pane reports to replacement owner", listOf(true), replacement)
            mode.value = "send"
            pump("Send pane hides sync") { replacement.lastOrNull() == false }
            requested.value = FilesPane.FolderSync
            pump("pending sync navigation settles") { composition?.isIdle() == true }
            assertFalse("Requested sync is not visible before the pane changes", replacement.last())
            mode.value = "sync"
            requested.value = null
            pump("sync pane visible after navigation") { replacement.lastOrNull() == true }
            mounted.value = false
            pump("unmounted pane hidden") { replacement.lastOrNull() == false }
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>({ host?.disposeComposition() }, { controller.close() },
                { composition?.close() }, { ShadowChoreographer.setFrameDelay(delay) },
                { ShadowChoreographer.setPaused(paused) })) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun recipientHeaderAndHistoryKeepExactStatusIdentityAndReachableActions() =
        inspectTransferPanel(pausedReferenceOnly = false)

    @Test fun pausedDuplicateReferencesAppearBesideStatusAndKeepExactKeyboardActions() =
        inspectTransferPanel(pausedReferenceOnly = true)

    @Test fun pausedWideDoubledCollisionCaptureHasExactVisibleReference() =
        inspectTransferPanel(pausedReferenceOnly = true, wideDoubledCollisionOnly = true)

    @Test fun pausedTransferShowsKnownRecipientAndKeepsExactKeyboardActions() =
        inspectTransferPanel(pausedReferenceOnly = true, knownPausedRecipientOnly = true)

    private fun inspectTransferPanel(
        pausedReferenceOnly: Boolean,
        wideDoubledCollisionOnly: Boolean = false,
        knownPausedRecipientOnly: Boolean = false,
    ) {
        val cases = when {
            knownPausedRecipientOnly -> listOf(Triple(360, 640, ThemeMode.Light))
            wideDoubledCollisionOnly -> listOf(Triple(900, 412, ThemeMode.Dark))
            else -> listOf(Triple(360, 640, ThemeMode.Light), Triple(360, 640, ThemeMode.Dark), Triple(900, 412, ThemeMode.Dark))
        }
        for ((width, height, mode) in cases) {
            var viewportWidth = width
            val textScale = mutableStateOf(1f)
            var renderedTextScale: Float? = null
            val showDevices = mutableStateOf(false)
            val reviewActive = mutableStateOf(true)
            val heldDraft = mutableStateOf(false)
            val incomingReview = mutableStateOf<IncomingFileReview?>(null)
            val recipient = TransferRecipient("2".repeat(64), "3".repeat(64))
            val owner = TransferOwner("1".repeat(64), 7, "fixture-provider")
            val longName = "Research notes and extension settings for the entire shared project archive.txt"
            val offer = TransferOffer("a".repeat(32), longName, 2048, "b".repeat(64))
            val completed = TransferView("outgoing", false, offer, recipient, TransferPhase.Completed, 2048,
                null, null, false, false, false)
            val saved = completed.copy(id = "saved", incoming = true,
                offer = offer.copy(fileName = "Earlier selected document.txt"), phase = TransferPhase.SavedToProvider,
                destinationUri = "content://fixture/saved", historicalReceipt = true)
            val state = mutableStateOf(TransferSnapshot(owner, listOf(completed, saved), null, false, true))
            fun observedOfferReview(): IncomingFileReview? = TransferRuntimeSnapshot(state.value, false, false, null)
                .incomingFileReview(owner.accountId, owner.accountGeneration)
                .takeIf { reviewActive.value && !heldDraft.value }
            val recipientLabels = mutableStateOf(emptyList<TransferRecipientLabel>())
            val receiptDirectoryAvailable = mutableStateOf(true)
            val composerFilter = mutableStateOf<TransferRecipient?>(null)
            val recipientsLoading = mutableStateOf(false)
            val explicitRecipientSelection = mutableStateOf(false)
            val restoredComposerReady = mutableStateOf(true)
            val unavailable = "The selected device is unavailable in the current list. Refresh devices or explicitly choose another recipient."
            val emptyMessage = mutableStateOf("Connect a device or person to send a file.")
            val actions = mutableListOf<String>()
            val selectedRecipients = mutableListOf<TransferRecipient>()
            val controller = Robolectric.buildActivity(ComponentActivity::class.java)
            val paused = ShadowChoreographer.isPaused()
            val delay = ShadowChoreographer.getFrameDelay()
            var host: ComposeView? = null
            var composition: OwnedComposeFixture? = null
            var primaryFailure: Throwable? = null
            fun roots(view: View): List<ViewRootForTest> = buildList {
                fun visit(current: View) {
                    if (current is ViewRootForTest) add(current)
                    if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
                }
                visit(view)
            }
            fun nodes(unmerged: Boolean = false): List<SemanticsNode> = buildList {
                fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
                roots(controller.get().window.decorView).forEach { root ->
                    visit(if (unmerged) root.semanticsOwner.unmergedRootSemanticsNode else root.semanticsOwner.rootSemanticsNode)
                }
            }
            fun hasText(node: SemanticsNode, value: String) = node.config.contains(SemanticsProperties.Text) &&
                node.config[SemanticsProperties.Text].any { it.text == value }
            fun text(value: String) = nodes().first { hasText(it, value) }
            fun action(value: String) = nodes().first { hasText(it, value) && it.config.contains(SemanticsActions.OnClick) }
            fun frame(description: String, ready: () -> Boolean) {
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                do {
                    androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    val decor = controller.get().window.decorView
                    decor.measure(View.MeasureSpec.makeMeasureSpec(viewportWidth, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, viewportWidth, height)
                    roots(decor).forEach { it.measureAndLayoutForTest() }
                    if (ready()) return
                    Thread.sleep(2)
                } while (System.nanoTime() < deadline)
                val rendered = runCatching {
                    nodes().filter { it.config.contains(SemanticsProperties.Text) }.take(40).map { node ->
                        val focused = if (node.config.contains(SemanticsProperties.Focused))
                            node.config[SemanticsProperties.Focused] else null
                        "id=${node.id},text=${node.config[SemanticsProperties.Text].joinToString { it.text }.take(240)}," +
                            "position=${node.positionInRoot},size=${node.size},focused=$focused"
                    }
                }.getOrElse { listOf("Unable to inspect semantics: ${it.javaClass.name}: ${it.message}") }
                fail("Send panel did not reach $description at ${viewportWidth}x$height (initial ${width}x$height): " +
                    "requestedFont=${textScale.value},renderedFont=$renderedTextScale," +
                    "entries=${state.value.entries.map { it.id to it.phase }}; " +
                    "${composition?.diagnostics()}; semantics=$rendered")
            }
            fun scroll() = nodes().single { it.config.contains(SemanticsActions.ScrollBy) &&
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }
            fun visible(node: SemanticsNode): Boolean {
                val viewport = scroll().boundsInRoot
                val position = node.positionInRoot
                return position.x.isFinite() && position.y.isFinite() && node.size.width > 0 && node.size.height > 0 &&
                    position.x >= viewport.left && position.y >= viewport.top &&
                    position.x + node.size.width <= viewport.right && position.y + node.size.height <= viewport.bottom
            }
            val touchObservations = mutableListOf<String>()
            fun observeTouch(value: String, phase: String) {
                val sample = runCatching {
                    val scrolling = scroll()
                    val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                    val label = text(value)
                    val control = nodes().firstOrNull { hasText(it, value) && it.config.contains(SemanticsActions.OnClick) }
                    "$phase textId=${label.id},textPosition=${label.positionInRoot},textSize=${label.size}," +
                        "textVisual=${label.boundsInRoot},actionId=${control?.id},actionPosition=${control?.positionInRoot}," +
                        "actionSize=${control?.size},actionVisual=${control?.boundsInRoot},touch=${control?.touchBoundsInRoot}," +
                        "scrollId=${scrolling.id},viewport=${scrolling.boundsInRoot},scroll=${range.value()}/${range.maxValue()}"
                }.getOrElse { "observation failed: ${it.javaClass.name}" }
                if (touchObservations.size < 12) touchObservations += sample else touchObservations[11] = sample
            }
            fun reveal(value: String, requireTouch: Boolean = false) {
                fun ready(): Boolean {
                    if (!visible(text(value))) return false
                    if (!requireTouch) return true
                    val bounds = action(value).touchBoundsInRoot
                    val viewport = scroll().boundsInRoot
                    return bounds.left.isFinite() && bounds.top.isFinite() && bounds.right.isFinite() && bounds.bottom.isFinite() &&
                        bounds.width > 0f && bounds.height > 0f &&
                        bounds.left >= viewport.left && bounds.top >= viewport.top &&
                        bounds.right <= viewport.right && bounds.bottom <= viewport.bottom
                }
                repeat(4) {
                    if (ready()) return
                    val scrolling = scroll()
                    val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                    val delta = text(value).positionInRoot.y - scrolling.boundsInRoot.center.y
                    val expected = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                    observeTouch(value, "before scroll delta=$delta expected=$expected")
                    assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    frame("scroll to $value") {
                        val current = scroll().config[SemanticsProperties.VerticalScrollAxisRange]
                        observeTouch(value, "scroll frame expected=$expected")
                        ready() || kotlin.math.abs(current.value() - expected) <= .5f
                    }
                }
                assertTrue("Full text/control is reachable: $value", ready())
            }
            fun assertFullText(value: String) {
                reveal(value)
                val node = text(value)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(value, layout.layoutInput.text.text)
                assertTrue(layout.lineCount > 0)
                assertEquals(value.length, layout.getLineEnd(layout.lineCount - 1))
                for (line in 0 until layout.lineCount) {
                    assertFalse(layout.isLineEllipsized(line))
                    assertTrue(layout.getLineLeft(line).isFinite() && layout.getLineLeft(line) >= -.5f)
                    assertTrue(layout.getLineRight(line).isFinite() && layout.getLineRight(line) <= node.size.width + .5f)
                }
            }
            fun click(value: String) {
                touchObservations.clear()
                try {
                    observeTouch(value, "before reveal")
                    reveal(value, requireTouch = true)
                    observeTouch(value, "after reveal")
                    val node = action(value)
                    val bounds = node.touchBoundsInRoot
                    val viewport = scroll().boundsInRoot
                    val density = controller.get().resources.displayMetrics.density
                    assertTrue("48dp touch target for $value", bounds.width >= 48f * density && bounds.height >= 48f * density)
                    assertTrue("Touch target fully visible for $value", bounds.left >= viewport.left && bounds.top >= viewport.top &&
                        bounds.right <= viewport.right && bounds.bottom <= viewport.bottom)
                    assertFalse(node.config.contains(SemanticsProperties.Disabled))
                    assertTrue(requireNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
                    frame("keyboard focus on $value") { action(value).config[SemanticsProperties.Focused] }
                    assertTrue(requireNotNull(action(value).config[SemanticsActions.OnClick].action).invoke())
                } catch (failure: Throwable) {
                    try {
                        observeTouch(value, "failure")
                        val decor = controller.get().window.decorView
                        println("Owned Send touch failure: label=$value viewport=${width}x$height theme=$mode " +
                            "density=${controller.get().resources.displayMetrics.density},decor=${decor.width}x${decor.height}; " +
                            touchObservations.joinToString("; "))
                        val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                        if (!captureDirectory.isNullOrBlank()) {
                            val view = requireNotNull(host)
                            check(view.width == width && view.height == height)
                            val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                            try {
                                view.draw(android.graphics.Canvas(image))
                                val directory = java.io.File(captureDirectory).toPath()
                                check(java.nio.file.Files.isDirectory(directory))
                                val output = directory.resolve("${testName.methodName}-send-touch-failure-${width}x$height-${mode.name.lowercase()}.png")
                                java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                    java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                            } finally { image.recycle() }
                        }
                    } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                    throw failure
                }
            }
            fun recipientRow() = nodes().single {
                it.config.contains(SemanticsProperties.TestTag) &&
                    it.config[SemanticsProperties.TestTag] == "transfer-recipient-actions"
            }
            fun recipientAction(label: String) = recipientRow().children.single {
                hasText(it, label) && it.config.contains(SemanticsActions.OnClick)
            }
            fun fullTouchVisible(node: SemanticsNode): Boolean {
                val touch = node.touchBoundsInRoot
                val viewport = scroll().boundsInRoot
                val density = controller.get().resources.displayMetrics.density
                return visible(node) && touch.width >= 48f * density && touch.height >= 48f * density &&
                    touch.left >= viewport.left && touch.right <= viewport.right &&
                    touch.top >= viewport.top && touch.bottom <= viewport.bottom
            }
            fun assertRecipientActions(identityLabel: String) {
                for (label in listOf(identityLabel, "Choose files")) {
                    assertFullText(label)
                    reveal(label, requireTouch = true)
                    assertTrue("Recipient action remains reachable: $label", fullTouchVisible(recipientAction(label)))
                }
                val row = recipientRow()
                val identity = recipientAction(identityLabel)
                val choose = recipientAction("Choose files")
                val density = controller.get().resources.displayMetrics.density
                val gap = 8f * density
                val fits = identity.size.width + gap + choose.size.width <= row.size.width + .5f
                val sameRow = kotlin.math.abs(identity.positionInRoot.y - choose.positionInRoot.y) <= .5f
                println("Recipient actions font=${textScale.value} row=${row.positionInRoot}/${row.size} " +
                    "identity=${identity.positionInRoot}/${identity.size} choose=${choose.positionInRoot}/${choose.size} " +
                    "identityTouch=${identity.touchBoundsInRoot} chooseTouch=${choose.touchBoundsInRoot} " +
                    "fits=$fits sameRow=$sameRow")
                assertTrue(row.size.width > 0 && row.size.height > 0)
                for (node in listOf(identity, choose)) {
                    assertTrue(node.positionInRoot.x >= row.positionInRoot.x - .5f &&
                        node.positionInRoot.x + node.size.width <= row.positionInRoot.x + row.size.width + .5f)
                    assertTrue(node.positionInRoot.y >= row.positionInRoot.y - .5f &&
                        node.positionInRoot.y + node.size.height <= row.positionInRoot.y + row.size.height + .5f)
                }
                if (fits) {
                    assertTrue("Fitting recipient controls share one row", sameRow)
                    assertTrue(choose.positionInRoot.x >= identity.positionInRoot.x + identity.size.width + gap - .5f)
                    val targetHeight = maxOf(identity.touchBoundsInRoot.height, choose.touchBoundsInRoot.height)
                    assertTrue("Fitting actions use one interactive-target-height row", row.size.height <= targetHeight + .5f)
                } else {
                    assertFalse(sameRow)
                    assertTrue(choose.positionInRoot.y >= identity.positionInRoot.y + identity.size.height + 4f * density - .5f)
                }
            }
            fun awaitRecipientFocus(id: Int, label: String) {
                // Ordinary frames only: do not reveal or refocus after changing disclosure state.
                frame("recipient disclosure keeps the same visible focused action") {
                    val node = recipientAction(label)
                    node.id == id && node.config[SemanticsProperties.Focused] && fullTouchVisible(node)
                }
                assertEquals(id, recipientAction(label).id)
                assertTrue(recipientAction(label).config[SemanticsProperties.Focused])
                assertTrue(fullTouchVisible(recipientAction(label)))
            }
            try {
                ShadowChoreographer.setPaused(true)
                ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
                controller.setup().visible()
                composition = OwnedComposeFixture(controller.get(), "Send panel ${width}x$height $mode")
                host = ComposeView(controller.get()).apply {
                    checkNotNull(composition).install(this)
                    setContent {
                        CompositionLocalProvider(LocalDensity provides Density(LocalDensity.current.density, textScale.value)) {
                            val density = LocalDensity.current
                            SideEffect { renderedTextScale = density.fontScale }
                            CenteralTheme(mode) {
                                Surface(Modifier.fillMaxSize()) {
                                    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp)) {
                                        if (showDevices.value) {
                                            observedOfferReview()?.let { review ->
                                                ReviewIncomingFilesButton(review, ::observedOfferReview) {
                                                    incomingReview.value = it
                                                    showDevices.value = false
                                                }
                                            }
                                        } else FileTransfersPanel(state.value, recipientLabels.value.filter { composerFilter.value == null || it.recipient == composerFilter.value }, recipientsLoading.value,
                                            onRefreshRecipients = { actions += "refresh" }, onOpenDevices = { actions += "devices" },
                                            onOpenPeople = { actions += "people" },
                                            onSelectFile = { selectedRecipients += it; actions += "select" },
                                            onChooseDestination = { actions += "choose:$it" }, onAcceptSavedDestination = { actions += "ack:$it" },
                                            onDecline = { actions += "decline:$it" }, onCancel = { actions += "cancel:$it" },
                                            onResume = { actions += "resume:$it" }, onResolve = { actions += "resolve:$it" },
                                            onCloseSession = { actions += "cleanup:$it" }, emptyRecipientsMessage = emptyMessage.value,
                                            explicitRecipientSelection = explicitRecipientSelection.value,
                                            restoredComposerReady = restoredComposerReady.value,
                                            incomingReview = incomingReview.value,
                                            incomingReviewCurrent = { observedOfferReview() == it },
                                            onIncomingReviewFinished = { incomingReview.value = null },
                                            receiptPeers = recipientLabels.value.takeIf { receiptDirectoryAvailable.value && !recipientsLoading.value })
                                    }
                                }
                            }
                        }
                    }
                }
                controller.get().setContentView(host)
                frame("header and terminal history") { nodes().any { hasText(it, "Recipient") } && nodes().any { hasText(it, longName) } }
                val composeRoot = roots(controller.get().window.decorView).single()
                assertEquals(width, composeRoot.view.width)
                assertEquals(height, composeRoot.view.height)
                println("Owned Send panel viewport=${composeRoot.view.width}x${composeRoot.view.height}, density=${controller.get().resources.displayMetrics.density}, theme=$mode")
                val inputMode = ReflectionHelpers.callInstanceMethod<InputModeManager>(composeRoot, "getInputModeManager")
                assertTrue(inputMode.requestInputMode(InputMode.Keyboard))
                assertEquals(0, nodes().count { hasText(it, "Send files") })
                assertEquals(1, nodes().count { hasText(it, "Refresh devices") && it.config.contains(SemanticsActions.OnClick) })
                val traversalIds = nodes().map { it.id }
                assertTrue(traversalIds.indexOf(text("Recipient").id) < traversalIds.indexOf(action("Refresh devices").id))
                assertTrue(text("Recipient").positionInRoot.y <= action("Refresh devices").positionInRoot.y + action("Refresh devices").size.height)
                assertFalse(nodes().any { hasText(it, "Cancel") || hasText(it, "Resume") || hasText(it, "Acknowledge previous receipt") })
                assertTrue(actions.isEmpty())
                fun columnsMatch(wide: Boolean): Boolean {
                    val composer = text("Recipient")
                    val history = text("Transfers")
                    return if (wide) history.positionInRoot.x > composer.positionInRoot.x + composer.size.width &&
                        history.positionInRoot.y <= composer.positionInRoot.y &&
                        composer.positionInRoot.y - history.positionInRoot.y <= 48f * controller.get().resources.displayMetrics.density
                    else kotlin.math.abs(history.positionInRoot.x - composer.positionInRoot.x) <= .5f &&
                        history.positionInRoot.y > composer.positionInRoot.y + composer.size.height
                }
                assertTrue("Actual available width determines the two task columns", columnsMatch(width == 900))
                assertEquals("The panel retains a single outer vertical scroller", 1, nodes().count {
                    it.config.contains(SemanticsActions.ScrollBy) && it.config.contains(SemanticsProperties.VerticalScrollAxisRange) })
                val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                if (!pausedReferenceOnly && !captureDirectory.isNullOrBlank()) {
                    val view = requireNotNull(host)
                    val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        view.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("${testName.methodName}-send-panel-${width}x$height-${mode.name.lowercase()}.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { image.recycle() }
                }
                fun captureHistory(label: String) {
                    if (captureDirectory.isNullOrBlank()) return
                    val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        requireNotNull(host).draw(android.graphics.Canvas(image))
                        val output = java.io.File(captureDirectory).toPath()
                            .resolve("${testName.methodName}-send-history-$label-${width}x$height-${mode.name.lowercase()}.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { image.recycle() }
                }
                fun activatePausedAction(label: String) {
                    if (!pausedReferenceOnly) {
                        click(label)
                        return
                    }
                    reveal(label, requireTouch = true)
                    val node = action(label)
                    assertTrue(fullTouchVisible(node))
                    assertTrue(requireNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
                    frame("paused keyboard action $label") {
                        action(label).id == node.id && action(label).config[SemanticsProperties.Focused]
                    }
                    val pressed = controller.get().dispatchKeyEvent(android.view.KeyEvent(
                        android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER,
                    ))
                    val released = controller.get().dispatchKeyEvent(android.view.KeyEvent(
                        android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER,
                    ))
                    assertTrue("The focused $label control handles Enter", pressed && released)
                }
                fun inspectEarlyPausedReference(
                    references: List<String>, scale: Float, presentation: String,
                    namedPeer: String? = null,
                ) {
                    val density = controller.get().resources.displayMetrics.density
                    val status = "Ready to resume"
                    val checkpoint = "No file data confirmed in this attempt · ${formatTransferBytes(offer.size)} file"
                    fun rows(label: String) = nodes().filter { hasText(it, label) }.sortedBy { it.positionInRoot.y }
                    val titles = rows(longName)
                    val phases = rows(status)
                    val checkpoints = rows(checkpoint)
                    val peers = rows(namedPeer ?: "To device ${recipient.deviceId.take(12)}")
                    val accounts = rows("Account ${recipient.accountId.take(12)}")
                    assertEquals(2, titles.size)
                    assertEquals(2, phases.size)
                    assertEquals(2, checkpoints.size)
                    assertEquals(2, peers.size)
                    assertEquals(2, accounts.size)
                    val referenceRows = references.map { text("Transfer $it") }
                    for (index in references.indices) {
                        val title = titles[index]
                        val phase = phases[index]
                        val reference = referenceRows[index]
                        val progress = checkpoints[index]
                        val phaseTop = phase.positionInRoot.y
                        val phaseBottom = phaseTop + phase.size.height
                        val refTop = reference.positionInRoot.y
                        val refBottom = refTop + reference.size.height
                        assertTrue(title.positionInRoot.y + title.size.height <= phaseTop + .5f)
                        val sameLine = refTop < phaseBottom && refBottom > phaseTop
                        if (sameLine) {
                            assertTrue(reference.positionInRoot.x >= phase.positionInRoot.x + phase.size.width + 8 * density - .5f)
                        } else {
                            assertTrue("The wrapped reference starts immediately after its own status",
                                refTop >= phaseBottom - .5f && refTop <= phaseBottom + 4 * density + .5f)
                        }
                        assertTrue("The reference precedes progress, device and account labels",
                            listOf(progress, peers[index], accounts[index]).all { refBottom <= it.positionInRoot.y + .5f })
                        if (presentation == "short" && scale == 1f) assertTrue("The short reference fits beside status", sameLine)
                        if (presentation == "collision" && width == 360 && scale == 2f) {
                            val layouts = mutableListOf<TextLayoutResult>()
                            assertTrue(requireNotNull(reference.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                            assertTrue("The exact collision ID wraps at compact doubled text", layouts.single().lineCount >= 2)
                        }
                        println("Paused reference $mode ${width}x$height ${scale}x $presentation card ${index+1}: " +
                            "title=${title.positionInRoot}/${title.size}, status=${phase.positionInRoot}/${phase.size}, " +
                            "reference=${reference.positionInRoot}/${reference.size}, checkpoint=${progress.positionInRoot}/${progress.size}")
                    }
                    val topReference = "Transfer ${references.first()}"
                    fun anchorDestination(scrolling: SemanticsNode): Float {
                        val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                        val delta = text(longName).positionInRoot.y - scrolling.boundsInRoot.top - 16 * density
                        return java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                    }
                    repeat(4) { attempt ->
                        val scrolling = scroll()
                        val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                        val start = range.value()
                        val destination = anchorDestination(scrolling)
                        val titleTop = text(longName).positionInRoot.y
                        val referenceTop = text(topReference).positionInRoot.y
                        val focused = nodes().filter { it.config.contains(SemanticsProperties.Focused) &&
                            it.config[SemanticsProperties.Focused] }.map { it.id }
                        println("Paused capture anchor $presentation attempt=$attempt scroll=$start/$destination " +
                            "title=$titleTop reference=$referenceTop viewport=${scrolling.boundsInRoot} focused=$focused")
                        if (kotlin.math.abs(destination - start) <= 1f && visible(text(longName)) &&
                            visible(text(status)) && visible(text(topReference))) {
                            if (namedPeer != null) {
                                assertTrue("The complete first named paused card is visible",
                                    listOf(rows(checkpoint).first(), rows(namedPeer).first(),
                                        rows("Account ${recipient.accountId.take(12)}").first()).all { visible(it) })
                                for (label in listOf("Identity details", "Resume")) {
                                    val description = if (label == "Resume") "Resume transfer ${references.first()}"
                                        else "Identity details for transfer ${references.first()}"
                                    val control = nodes().single { node ->
                                        node.config.contains(SemanticsActions.OnClick) &&
                                            node.config.contains(SemanticsProperties.ContentDescription) &&
                                            node.config[SemanticsProperties.ContentDescription] == listOf(description)
                                    }
                                    assertTrue("$label is fully visible on the named card", fullTouchVisible(control))
                                }
                            }
                            captureHistory("paused-reference-$presentation-font-${scale.toInt()}")
                            return
                        }
                        assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action)
                            .invoke(0f, destination - start))
                        var previous: Triple<Float, Float, Float>? = null
                        frame("first-card anchor scroll settles for $presentation") {
                            val current = scroll().config[SemanticsProperties.VerticalScrollAxisRange]
                            val sample = Triple(current.value(), text(longName).positionInRoot.y, text(topReference).positionInRoot.y)
                            val stable = previous == sample
                            previous = sample
                            stable && (kotlin.math.abs(sample.first - destination) <= 1f ||
                                sample.first != start || sample.second != titleTop || sample.third != referenceTop)
                        }
                    }
                    fail("First paused title, status and exact reference are not fully visible at the matched anchor")
                }
                val firstOffer = offer.copy(id = "12345678" + "1".repeat(24))
                fun inspectPausedReferences() {
                    // Same filename, peer, status and zero progress still identify distinct protocol offers.
                    // Local row IDs are action identities; incoming rows deliberately use a different session ID.
                    viewportWidth = width
                    val peerIdentity = "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}"
                    recipientLabels.value = emptyList()
                    val secondOffer = offer.copy(id = "87654321" + "2".repeat(24))
                    val firstCopy = completed.copy(id = firstOffer.id, offer = firstOffer,
                        phase = TransferPhase.ReadyToResume, transferredBytes = 0)
                    val secondCopy = firstCopy.copy(id = secondOffer.id, offer = secondOffer)
                    fun referencedControl(description: String, label: String): SemanticsNode = nodes().single {
                        it.config.contains(SemanticsActions.OnClick) && hasText(it, label) &&
                            it.config.contains(SemanticsProperties.ContentDescription) &&
                            it.config[SemanticsProperties.ContentDescription] == listOf(description)
                    }
                    fun focusReferencedIdentity(reference: String): Int {
                        val description = "Identity details for transfer $reference"
                        val identity = referencedControl(description, "Identity details")
                        assertTrue(requireNotNull(identity.config[SemanticsActions.RequestFocus].action).invoke())
                        frame("exact transfer $reference identity takes visible keyboard focus") {
                            val current = referencedControl(description, "Identity details")
                            current.id == identity.id && current.config[SemanticsProperties.Focused] && fullTouchVisible(current)
                        }
                        return identity.id
                    }
                    val scales = if (wideDoubledCollisionOnly || knownPausedRecipientOnly) listOf(2f) else listOf(1f, 2f)
                    for (scale in scales) {
                        textScale.value = scale
                        val beforeReferenceActions = actions.toList()
                        val copies = listOf(firstCopy, secondCopy)
                        state.value = TransferSnapshot(owner.copy(accountGeneration = 100 + scale.toLong()), copies, null, false, true)
                        frame("same-file references distinguish identical paused cards") {
                            nodes().any { hasText(it, "Transfer 12345678…") } &&
                                nodes().any { hasText(it, "Transfer 87654321…") } &&
                                nodes().count { hasText(it, "Ready to resume") } == 2
                        }
                        if (knownPausedRecipientOnly) {
                            recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", "QA desktop"))
                            val namedPeer = "To QA desktop · ${recipient.deviceId.take(12)}"
                            val account = "Account ${recipient.accountId.take(12)}"
                            frame("each paused transfer uses the known device and keeps the account reference") {
                                nodes().count { hasText(it, namedPeer) } == 2 && nodes().count { hasText(it, account) } == 2
                            }
                            assertFullText(namedPeer)
                            inspectEarlyPausedReference(listOf("87654321…", "12345678…"), scale, "known-peer", namedPeer)
                        }
                        if (pausedReferenceOnly && !wideDoubledCollisionOnly && !knownPausedRecipientOnly) inspectEarlyPausedReference(
                            listOf("87654321…", "12345678…"), scale, "short",
                        )
                        assertEquals(2, nodes().count { hasText(it, longName) })
                        assertTrue(text("Transfer 87654321…").positionInRoot.y < text("Transfer 12345678…").positionInRoot.y)
                        assertFullText("Transfer 12345678…")
                        assertFullText("Transfer 87654321…")
                        for (reference in listOf("12345678…", "87654321…")) {
                            referencedControl("Identity details for transfer $reference", "Identity details")
                            referencedControl("Resume transfer $reference", "Resume")
                        }
                        assertEquals(action("Identity details").id,
                            referencedControl("Identity details for transfer 87654321…", "Identity details").id)
                        activatePausedAction("Identity details")
                        frame("disclosure shows the exact first visible offer reference") {
                            nodes().any { hasText(it, "Transfer reference\n${secondOffer.id}") }
                        }
                        assertFalse(nodes().any { hasText(it, "Transfer reference\n${firstOffer.id}") })
                        assertFullText("Transfer reference\n${secondOffer.id}")
                        assertTrue(nodes().any { hasText(it, peerIdentity) })
                        val referenceDisclosure = action("Hide identity").id
                        assertEquals(referenceDisclosure,
                            referencedControl("Hide identity for transfer 87654321…", "Hide identity").id)
                        activatePausedAction("Hide identity")
                        frame("reference disclosure restores the same focused control") {
                            action("Identity details").id == referenceDisclosure &&
                                action("Identity details").config[SemanticsProperties.Focused]
                        }
                        val resume = referencedControl("Resume transfer 87654321…", "Resume")
                        assertEquals(action("Resume").id, resume.id)
                        activatePausedAction("Resume")
                        assertEquals(beforeReferenceActions + "resume:${secondCopy.id}", actions)
                        assertEquals(copies, state.value.entries)
                        if (knownPausedRecipientOnly) continue
                        if (!pausedReferenceOnly && scale == 2f) captureHistory("same-file-reference")

                        // A colliding compact prefix must not make the two references identical again.
                        // Keep the surviving row focused while replacing its neighbor, and observe
                        // its real identity/focus before deliberately navigating to the other card.
                        val retainedIdentity = if (!pausedReferenceOnly) focusReferencedIdentity("12345678…") else null
                        val collidingOffer = secondOffer.copy(id = "12345678" + "2".repeat(24))
                        state.value = state.value.copy(entries = listOf(firstCopy,
                            secondCopy.copy(id = collidingOffer.id, offer = collidingOffer)))
                        frame("reference prefix collision expands both exact IDs") {
                            nodes().any { hasText(it, "Transfer ${firstOffer.id}") } &&
                                nodes().any { hasText(it, "Transfer ${collidingOffer.id}") }
                        }
                        if (retainedIdentity != null) {
                            fun retainedControl() = referencedControl("Identity details for transfer ${firstOffer.id}", "Identity details")
                            frame("neighbor replacement preserves the same focused transfer identity") {
                                val current = retainedControl()
                                current.id == retainedIdentity && current.config[SemanticsProperties.Focused]
                            }
                            // The neighbor's expanded reference changes this control's position,
                            // not its size or disclosure state. Reveal the already focused node
                            // through the owned scroller; never refocus it to satisfy retention.
                            val retained = retainedControl()
                            if (!fullTouchVisible(retained)) {
                                val scrolling = scroll()
                                val viewport = scrolling.boundsInRoot
                                val density = controller.get().resources.displayMetrics.density
                                val touchInset = maxOf(0f, (48f * density - retained.size.height) / 2f)
                                val top = retained.positionInRoot.y - touchInset
                                val bottom = retained.positionInRoot.y + retained.size.height + touchInset
                                val pixels = if (top < viewport.top) kotlin.math.floor(top - viewport.top)
                                    else kotlin.math.ceil(bottom - viewport.bottom)
                                assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, pixels))
                            }
                            frame("scroll reveals the same focused transfer identity and its full touch target") {
                                val current = referencedControl("Identity details for transfer ${firstOffer.id}", "Identity details")
                                current.id == retainedIdentity && current.config[SemanticsProperties.Focused] && fullTouchVisible(current)
                            }
                        }
                        if (pausedReferenceOnly) inspectEarlyPausedReference(listOf(collidingOffer.id, firstOffer.id), scale, "collision")
                        assertFalse(nodes().any { hasText(it, "Transfer 12345678…") })
                        assertFullText("Transfer ${firstOffer.id}")
                        // Full-text inspection of another card is a separate navigation step.
                        // Otherwise ScrollBy competes with the previous card's focus relocation.
                        val neighborIdentity = if (retainedIdentity != null) focusReferencedIdentity(collidingOffer.id) else null
                        assertFullText("Transfer ${collidingOffer.id}")
                        if (neighborIdentity != null) {
                            val neighbor = referencedControl("Identity details for transfer ${collidingOffer.id}", "Identity details")
                            assertEquals(neighborIdentity, neighbor.id)
                            assertTrue("Reading the neighbor's full reference keeps its exact identity focused",
                                neighbor.config[SemanticsProperties.Focused])
                            val retained = referencedControl("Identity details for transfer ${firstOffer.id}", "Identity details")
                            assertEquals(retainedIdentity, retained.id)
                            assertFalse("Only explicit neighbor navigation moves keyboard focus", retained.config[SemanticsProperties.Focused])
                        }
                        for (reference in listOf(firstOffer.id, collidingOffer.id)) {
                            referencedControl("Identity details for transfer $reference", "Identity details")
                            referencedControl("Resume transfer $reference", "Resume")
                        }
                        assertEquals(beforeReferenceActions + "resume:${secondCopy.id}", actions)
                        if (pausedReferenceOnly) {
                            state.value = state.value.copy(entries = listOf(firstCopy))
                            frame("a single attempt has no disambiguation label") {
                                nodes().count { hasText(it, "Ready to resume") } == 1 &&
                                    nodes().none { hasText(it, "Transfer ${firstOffer.id}") || hasText(it, "Transfer 12345678…") }
                            }
                            assertEquals(beforeReferenceActions + "resume:${secondCopy.id}", actions)
                        }
                    }
                }
                if (pausedReferenceOnly) {
                    controller.windowFocusChanged(true)
                    frame("paused reference window accepts keyboard input") {
                        composeRoot.view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard
                    }
                    inspectPausedReferences()
                    continue
                }
                click("Refresh devices"); click("Devices"); click("People")
                assertEquals(listOf("refresh", "devices", "people"), actions)
                assertFullText(longName)
                assertFullText("Delivered and verified")
                assertFullText("Saved earlier · Current file not rechecked")
                val savedTitle = checkNotNull(saved.offer).fileName
                click(savedTitle)
                frame("historical receipt details expanded") { nodes().any { hasText(it,
                    "Already received and verified earlier. Acknowledging this receipt does not write the document again; its current contents have not been rechecked.") } }
                assertFullText("Already received and verified earlier. Acknowledging this receipt does not write the document again; its current contents have not been rechecked.")
                frame("full identity expanded") { nodes().any { hasText(it,
                    "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}") } }
                assertFullText("Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}")
                val focusedIdentity = action(savedTitle).id
                assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                viewportWidth = if (width == 900) 360 else 900
                frame("adaptive placement without replacing focused identity") { columnsMatch(viewportWidth == 900) }
                assertEquals(focusedIdentity, action(savedTitle).id)
                assertTrue("Resizing preserves keyboard focus", action(savedTitle).config[SemanticsProperties.Focused])
                assertTrue(action(savedTitle).config[SemanticsProperties.StateDescription] == "Expanded")
                assertFullText("Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}")
                viewportWidth = 900
                textScale.value = 1.5f
                frame("larger text returns to a readable stacked layout") { columnsMatch(false) }
                assertEquals(focusedIdentity, action(savedTitle).id)
                assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                assertFullText(longName)
                textScale.value = 1f
                viewportWidth = width
                frame("original layout restored without resetting disclosure") { columnsMatch(width == 900) }
                assertEquals(focusedIdentity, action(savedTitle).id)
                assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                assertTrue(action(savedTitle).config[SemanticsProperties.StateDescription] == "Expanded")
                val awaitingDestination = saved.copy(phase = TransferPhase.AwaitingDestination)
                state.value = TransferSnapshot(owner, listOf(awaitingDestination.copy(
                    destinationUri = null, historicalReceipt = false, transferredBytes = 0)), null, false, true)
                frame("new destination decision") { nodes().any { hasText(it, "Save to…") } }
                assertFullText("Choose where to save this incoming file")
                val offerPeer = TransferRecipientLabel(recipient, "Research team", "QA desktop")
                val namedOffer = "From QA desktop · ${recipient.deviceId.take(12)}"
                val bareOffer = "From device ${recipient.deviceId.take(12)}"
                val selectedOther = offerPeer.copy(recipient = recipient.copy(deviceId = "a".repeat(64)), deviceName = "Outgoing device")
                composerFilter.value = selectedOther.recipient
                explicitRecipientSelection.value = true
                recipientLabels.value = listOf(selectedOther, offerPeer)
                textScale.value = 2f
                frame("current named incoming offer at large text") { nodes().any { hasText(it, namedOffer) } }
                assertFullText(namedOffer)
                assertTrue(visible(text(namedOffer)))
                captureHistory("incoming-offer-named-font2")
                assertFullText("Account ${recipient.accountId.take(12)}")
                reveal("Save to…", requireTouch = true)
                reveal("Decline", requireTouch = true)
                val samePrefix = recipient.copy(deviceId = recipient.deviceId.take(12) + "4".repeat(52))
                val sharedDevice = recipient.copy(accountId = recipient.accountId.take(12) + "5".repeat(52))
                recipientLabels.value = listOf(offerPeer, offerPeer.copy(recipient = samePrefix), offerPeer.copy(recipient = sharedDevice))
                val resolvedDevice = "From QA desktop · ${recipient.deviceId.take(13)}"
                frame("colliding offer identities retain distinct device and account prefixes") {
                    nodes().any { hasText(it, resolvedDevice) } && nodes().any { hasText(it, "Account ${recipient.accountId.take(13)}") }
                }
                assertFullText(resolvedDevice)
                assertFullText("Account ${recipient.accountId.take(13)}")
                for (labels in listOf(emptyList(), listOf(offerPeer, offerPeer.copy(deviceName = "Other name")))) {
                    recipientLabels.value = labels
                    frame("incoming offer hides unresolved peer name") { nodes().any { hasText(it, bareOffer) } }
                    assertFalse(nodes().any { hasText(it, namedOffer) })
                }
                recipientLabels.value = listOf(offerPeer)
                frame("singleton offer name restored before directory failure") { nodes().any { hasText(it, namedOffer) } }
                receiptDirectoryAvailable.value = false
                frame("failed refresh with retained choices keeps offer anonymous") { nodes().any { hasText(it, bareOffer) } }
                assertFalse(nodes().any { hasText(it, namedOffer) })
                receiptDirectoryAvailable.value = true
                if (width == 360 && mode == ThemeMode.Light) {
                    val existing = state.value
                    val first = existing.entries.single().copy(incomingSessionOpen = true)
                    val second = first.copy(id = "second-review", offer = checkNotNull(first.offer).copy(
                        id = "e".repeat(32), fileName = "Review this incoming document.txt"))
                    val closed = first.copy(id = "closed-review", incomingSessionOpen = false)
                    val savedElsewhere = first.copy(id = "saved-review", destinationUri = "content://fixture/saved")
                    val historic = first.copy(id = "historical-review", historicalReceipt = true)
                    val noOffer = first.copy(id = "no-offer-review", offer = null)
                    val outgoing = first.copy(id = "outgoing-review", incoming = false)
                    val excluded = listOf(closed, savedElsewhere, historic, noOffer, outgoing)
                    state.value = existing.copy(entries = excluded + first)
                    showDevices.value = true
                    frame("one reviewable incoming file on Devices") { nodes().any { hasText(it, "Review incoming file") } }
                    assertFullText("Review incoming file")
                    assertTrue(fullTouchVisible(action("Review incoming file")))
                    val oldClick = checkNotNull(action("Review incoming file").config[SemanticsActions.OnClick].action)
                    state.value = existing.copy(entries = excluded + first + second)
                    oldClick()
                    assertTrue("An outdated offer set cannot open Files", showDevices.value)
                    val label = "Review incoming files (2)"
                    frame("two reviewable incoming files on Devices") { nodes().any { hasText(it, label) } }
                    assertFullText(label)
                    assertTrue(fullTouchVisible(action(label)))
                    captureHistory("devices-incoming-review-font2")
                    val clickReview = checkNotNull(action(label).config[SemanticsActions.OnClick].action)
                    heldDraft.value = true
                    clickReview()
                    assertTrue("A newer draft prevents a stale action from navigating", showDevices.value)
                    frame("held draft hides incoming route") { nodes().none { hasText(it, label) } }
                    heldDraft.value = false
                    frame("review action reattaches after the draft clears") { nodes().any { hasText(it, label) } }
                    val foregroundClick = checkNotNull(action(label).config[SemanticsActions.OnClick].action)
                    reviewActive.value = false
                    foregroundClick()
                    assertTrue("Background cannot navigate", showDevices.value)
                    frame("background hides incoming route") { nodes().none { hasText(it, label) } }
                    reviewActive.value = true
                    frame("review action reattaches in foreground") { nodes().any { hasText(it, label) } }
                    val ownerClick = checkNotNull(action(label).config[SemanticsActions.OnClick].action)
                    state.value = state.value.copy(owner = owner.copy(accountGeneration = owner.accountGeneration + 1))
                    ownerClick()
                    assertTrue("A replacement owner cannot use the old offer action", showDevices.value)
                    state.value = state.value.copy(owner = owner)
                    frame("original exact owner can reopen review") { nodes().any { hasText(it, label) } }
                    val beforeReview = actions.toList()
                    click(label)
                    val filename = checkNotNull(second.offer).fileName
                    frame("normal Send review reveals the live offer without a picker") {
                        !showDevices.value && incomingReview.value == null && nodes().any { hasText(it, filename) && visible(it) }
                    }
                    assertEquals(beforeReview, actions)
                    assertFullText(filename)
                    state.value = existing
                }
                state.value = state.value.copy(retiring = true)
                frame("retiring owner hides the offer name and disables its decision") {
                    nodes().any { hasText(it, bareOffer) } && action("Decline").config.contains(SemanticsProperties.Disabled)
                }
                assertTrue(action("Save to…").config.contains(SemanticsProperties.Disabled))
                recipientLabels.value = emptyList()
                receiptDirectoryAvailable.value = true
                composerFilter.value = null
                explicitRecipientSelection.value = false
                state.value = state.value.copy(retiring = false)
                textScale.value = 1f
                assertFalse(nodes().any { hasText(it, "Resume save") || hasText(it, "Acknowledge previous receipt") })
                state.value = TransferSnapshot(owner, listOf(awaitingDestination.copy(
                    historicalReceipt = false, transferredBytes = 0)), null, false, true)
                frame("saved destination decision") { nodes().any { hasText(it, "Resume save") } }
                assertFullText("Ready to resume saving to the selected location")
                assertFalse(nodes().any { hasText(it, "Choose where to save this incoming file") || hasText(it, "Save to…") ||
                    hasText(it, "Acknowledge previous receipt") })
                assertEquals(listOf("refresh", "devices", "people"), actions)
                emptyMessage.value = unavailable
                state.value = TransferSnapshot(owner, listOf(awaitingDestination), "A visible fixture error", false, true)
                frame("explicit saved receipt decision") { nodes().any { hasText(it, "Acknowledge previous receipt") } }
                assertFullText("Previous receipt awaiting acknowledgement")
                assertFalse(nodes().any { hasText(it, "Choose where to save this incoming file") || hasText(it, "Save to…") ||
                    hasText(it, "Resume save") })
                assertFullText(unavailable)
                assertFullText("A visible fixture error")
                assertFullText("Saved earlier · Current file not rechecked")
                assertFullText("Acknowledging this receipt does not write the document again; its current contents have not been rechecked.")
                assertTrue(text("Acknowledging this receipt does not write the document again; its current contents have not been rechecked.").positionInRoot.y < action("Acknowledge previous receipt").positionInRoot.y)
                click("Acknowledge previous receipt")
                assertEquals(listOf("refresh", "devices", "people", "ack:saved"), actions)
                assertFalse(actions.any { it == "select" || it.startsWith("choose:") || it.startsWith("cancel:") })
                state.value = TransferSnapshot(owner, emptyList(), null, false, true)
                val fallbackAccount = "Account · ${recipient.accountId.take(12)}"
                val deviceOnly = "Device ${recipient.deviceId.take(12)}"
                val bothIds = "$deviceOnly · Account ${recipient.accountId.take(12)}"
                for (unnamed in listOf("", recipient.accountId, recipient.accountId.chunked(8).joinToString("\u200B"))) {
                    recipientLabels.value = listOf(TransferRecipientLabel(recipient, unnamed, "Connected device"))
                    frame("fallback account shown once") {
                        nodes().any { hasText(it, fallbackAccount) } && nodes().any { hasText(it, deviceOnly) }
                    }
                    assertFalse(nodes().any { hasText(it, bothIds) })
                    assertFullText(fallbackAccount)
                    assertFullText(deviceOnly)
                }
                assertRecipientActions("Identity details")
                val recipientIdentityId = recipientAction("Identity details").id
                val beforeRecipientDisclosure = actions.toList()
                click("Identity details")
                frame("recipient full identity expanded") { nodes().any { hasText(it,
                    "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}") } }
                awaitRecipientFocus(recipientIdentityId, "Hide identity")
                assertRecipientActions("Hide identity")
                assertFullText("Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}")
                click("Hide identity")
                frame("recipient identity collapsed") { nodes().none { hasText(it,
                    "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}") } }
                awaitRecipientFocus(recipientIdentityId, "Identity details")
                assertEquals(beforeRecipientDisclosure, actions)
                assertTrue(selectedRecipients.isEmpty())
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", "Connected device"))
                frame("named account retains verification suffix") {
                    nodes().any { hasText(it, "Research team") } && nodes().any { hasText(it, bothIds) }
                }
                assertFalse(nodes().any { hasText(it, fallbackAccount) })
                assertFullText(bothIds)
                state.value = state.value.copy(entries = listOf(completed.copy(phase = TransferPhase.OutcomeUnknown,
                    sessionCleanupPending = true, canResolve = true)), canStartTransfer = false,
                    startBlock = TransferStartBlock.PreviousTransferRecovery)
                val blocked = "A previous transfer needs attention. Review its status in Transfers."
                frame("local admission reason and unavailable Choose file") {
                    nodes().any { hasText(it, blocked) } && action("Choose files").config.contains(SemanticsProperties.Disabled)
                }
                assertFullText(blocked)
                assertFullText("Check and close the earlier connection. Your saved file is kept; this does not send it again.")
                assertFullText("Finish previous attempt")
                if (width == 360) {
                    val scrolling = scroll()
                    val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                    assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, -range.value()))
                    frame("blocked recipient at initial scroll position") {
                        scroll().config[SemanticsProperties.VerticalScrollAxisRange].value() <= .5f &&
                            visible(text(blocked)) && visible(action("Choose files"))
                    }
                    if (!captureDirectory.isNullOrBlank()) {
                        val view = requireNotNull(host)
                        val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            view.draw(android.graphics.Canvas(image))
                            val output = java.io.File(captureDirectory).toPath()
                                .resolve("${testName.methodName}-send-blocked-recipient-${width}x$height-${mode.name.lowercase()}.png")
                            java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                        } finally { image.recycle() }
                    }
                }
                val beforeRecovery = actions.toList()
                assertFalse(action("Finish previous attempt").config.contains(SemanticsProperties.Disabled))
                click("Finish previous attempt")
                assertEquals(beforeRecovery + "resolve:${completed.id}", actions)
                assertTrue(action("Finish previous attempt").config[SemanticsProperties.Focused])
                assertFullText("Check and close the earlier connection. Your saved file is kept; this does not send it again.")
                reveal("Finish previous attempt", requireTouch = true)
                assertTrue("Recovery explanation remains visible with its action", visible(text("Check and close the earlier connection. Your saved file is kept; this does not send it again.")))
                if (!captureDirectory.isNullOrBlank()) {
                    val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        requireNotNull(host).draw(android.graphics.Canvas(image))
                        val output = java.io.File(captureDirectory).toPath()
                            .resolve("${testName.methodName}-send-recovery-action-${width}x$height-${mode.name.lowercase()}.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { image.recycle() }
                }
                state.value = state.value.copy(retiring = true)
                frame("retirement disables recovery") { action("Finish previous attempt").config.contains(SemanticsProperties.Disabled) }
                state.value = state.value.copy(retiring = false, entries = listOf(state.value.entries.single().copy(canResolve = false)))
                frame("unidentified connection offers no recovery action") {
                    !nodes().any { hasText(it, "Finish previous attempt") } && nodes().any { hasText(it, "The earlier connection could not be identified. Your saved file is kept and will not be sent again automatically.") }
                }
                assertFullText("The earlier connection could not be identified. Your saved file is kept and will not be sent again automatically.")
                assertEquals(beforeRecovery + "resolve:${completed.id}", actions)
                state.value = state.value.copy(entries = emptyList(), canStartTransfer = true, startBlock = null)
                frame("local admission restored") {
                    !nodes().any { hasText(it, blocked) } && !action("Choose files").config.contains(SemanticsProperties.Disabled)
                }
                assertFalse(actions.any { it == "select" || it.startsWith("choose:") || it.startsWith("cancel:") })

                // A newly added transfer belongs before retained history even when names match.
                // Its progress must not replace another row's disclosure state or focused node.
                recipientLabels.value = emptyList()
                val older = completed.copy(id = "older-same-name")
                val latestPeer = TransferRecipient("4".repeat(64), "5".repeat(64))
                var latest = completed.copy(id = "latest-same-name", recipient = latestPeer,
                    offer = offer.copy(id = "c".repeat(32)), phase = TransferPhase.ReadyToResume,
                    transferredBytes = 1024)
                val priorActions = actions.toList()
                state.value = TransferSnapshot(owner, listOf(older), null, false, true)
                frame("one older history row") {
                    nodes().count { hasText(it, longName) } == 1 && !nodes().any { hasText(it, "Hide identity") }
                }
                click("Identity details")
                frame("older identity expanded") { nodes().any { hasText(it, "Hide identity") } }
                val olderIdentityId = action("Hide identity").id
                val olderIdentity = "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}"
                val latestIdentity = "Account\n${latestPeer.accountId}\nDevice\n${latestPeer.deviceId}"
                state.value = state.value.copy(entries = listOf(older, latest))
                frame("new same-name transfer inserted") {
                    nodes().count { hasText(it, longName) } == 2 && nodes().any { hasText(it, "Resume") }
                }
                fun assertHistoryIdentityAndOrder() {
                    assertTrue(text("To device ${latestPeer.deviceId.take(12)}").positionInRoot.y <
                        text("To device ${recipient.deviceId.take(12)}").positionInRoot.y)
                    assertEquals(olderIdentityId, action("Hide identity").id)
                    assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                    assertEquals(1, nodes().count { hasText(it, olderIdentity) })
                    assertFalse(nodes().any { hasText(it, latestIdentity) })
                    assertEquals(2, nodes().count { hasText(it, longName) })
                }
                fun assertReceiptOutline(row: SemanticsNode, stage: String, outlineExpected: Boolean) {
                    assertTrue("The entire receipt control is in view", visible(row))
                    val density = controller.get().resources.displayMetrics.density
                    val image = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        requireNotNull(host).draw(android.graphics.Canvas(image))
                        val left = kotlin.math.round(row.positionInRoot.x).toInt()
                        val top = kotlin.math.round(row.positionInRoot.y).toInt()
                        val right = left + row.size.width - 1
                        val bottom = top + row.size.height - 1
                        val midX = (left + right) / 2
                        val midY = (top + bottom) / 2
                        val samples = listOf((midX to top + 1) to (midX to top - 1), (midX to bottom - 1) to (midX to bottom + 1),
                            (left + 1 to midY) to (left - 1 to midY), (right - 1 to midY) to (right + 1 to midY))
                        val contrasts = samples.map { (inside, outside) ->
                            val a = image.getPixel(inside.first, inside.second)
                            val b = image.getPixel(outside.first, outside.second)
                            androidx.core.graphics.ColorUtils.calculateContrast(a, b)
                        }
                        println("Receipt outline at ${width}x$height $mode ${textScale.value}x $stage, edge contrasts=$contrasts")
                        assertTrue("Expected outline=$outlineExpected at $mode ${textScale.value} $stage: $contrasts",
                            if (outlineExpected) contrasts.all { it >= 3.0 } else contrasts.all { it < 3.0 })
                        // Both chevron orientations stay inside the reserved icon inset.
                        val iconLeft = right - kotlin.math.round(22f * density).toInt()
                        val iconRight = right - kotlin.math.round(4f * density).toInt()
                        val iconHalfHeight = kotlin.math.round(9f * density).toInt()
                        val iconField = image.getPixel(iconLeft, midY - iconHalfHeight)
                        assertTrue("Chevron remains visibly separated from the focus outline",
                            (iconLeft..iconRight).any { x -> (midY - iconHalfHeight..midY + iconHalfHeight).any { y ->
                                androidx.core.graphics.ColorUtils.calculateContrast(image.getPixel(x, y), iconField) > 2.0
                            } })
                    } finally { image.recycle() }
                }
                assertHistoryIdentityAndOrder()
                assertEquals(priorActions, actions)
                reveal("Resume", requireTouch = true)
                captureHistory("newest-resume")
                val pausedResumeHelp = "Resuming checks the recipient's saved position."
                val pausedIdentityId = action("Identity details").id
                val pausedResumeId = action("Resume").id
                for (scale in listOf(2f, 1f)) {
                    textScale.value = scale
                    frame("paused actions reflow at font $scale") { columnsMatch(width == 900 && scale == 1f) }
                    assertFalse("Resume explanation is disclosed, not repeated in every paused card",
                        nodes().any { hasText(it, pausedResumeHelp) })
                    assertFullText("Ready to resume")
                    assertFullText("To device ${latestPeer.deviceId.take(12)}")
                    assertFullText("Account ${latestPeer.accountId.take(12)}")
                    reveal("Resume", requireTouch = true)
                    val resume = action("Resume")
                    val identity = action("Identity details")
                    assertEquals(pausedResumeId, resume.id)
                    assertEquals(pausedIdentityId, identity.id)
                    assertTrue("Disclosure remains before Resume in traversal",
                        nodes().indexOfFirst { it.id == identity.id } < nodes().indexOfFirst { it.id == resume.id })
                    val identityBottom = identity.positionInRoot.y + identity.size.height
                    if (scale == 1f) {
                        assertTrue("Ordinary paused actions share one row",
                            kotlin.math.abs(identity.positionInRoot.y - resume.positionInRoot.y) <= .5f)
                        assertTrue(identity.positionInRoot.x + identity.size.width <= resume.positionInRoot.x)
                    } else {
                        assertTrue("Large-text actions wrap without overlapping",
                            identityBottom <= resume.positionInRoot.y + .5f ||
                                identity.positionInRoot.x + identity.size.width <= resume.positionInRoot.x)
                    }
                    for (label in listOf("Identity details", "Resume")) {
                        reveal(label, requireTouch = true)
                        val touch = action(label).touchBoundsInRoot
                        val density = controller.get().resources.displayMetrics.density
                        assertTrue("Paused $label keeps 48dp touch size", touch.width >= 48f * density && touch.height >= 48f * density)
                    }
                    click("Identity details")
                    frame("paused disclosure includes exact identity and resume explanation") {
                        nodes().any { hasText(it, latestIdentity) } && nodes().any { hasText(it, pausedResumeHelp) }
                    }
                    assertFullText(latestIdentity)
                    assertFullText(pausedResumeHelp)
                    click("Hide identity")
                    frame("paused identity collapses without altering work") {
                        nodes().none { hasText(it, latestIdentity) || hasText(it, pausedResumeHelp) }
                    }
                    assertEquals(pausedIdentityId, action("Identity details").id)
                    assertTrue(action("Identity details").config[SemanticsProperties.Focused])
                    try {
                        frame("collapsed identity remains focused and fully visible") {
                            val identity = action("Identity details")
                            identity.id == pausedIdentityId && identity.config[SemanticsProperties.Focused] && visible(identity)
                        }
                        assertTrue(visible(action("Identity details")))
                    } catch (failure: Throwable) {
                        // Observe after the original assertion fails; never reveal, refocus, retry or turn it into a pass.
                        try {
                            fun collapseGeometry(): String {
                                val node = action("Identity details")
                                val scrolling = scroll()
                                val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                                return "id=${node.id},focused=${node.config[SemanticsProperties.Focused]}," +
                                    "position=${node.positionInRoot},size=${node.size},bounds=${node.boundsInRoot}," +
                                    "touch=${node.touchBoundsInRoot},viewport=${scrolling.boundsInRoot}," +
                                    "scroll=${range.value()}/${range.maxValue()},visible=${visible(node)}," +
                                    "composition=${composition?.diagnostics()}"
                            }
                            println("Identity collapse original failure viewport=${viewportWidth}x$height theme=$mode " +
                                "font=$scale density=${controller.get().resources.displayMetrics.density}; " +
                                "pre-click=${touchObservations.joinToString("; ")}; immediate=${collapseGeometry()}")
                            captureHistory("identity-collapse-failure-immediate-font${scale.toInt()}")
                            var previousGeometry: String? = null
                            var stableFrames = 0
                            var observedFrames = 0
                            frame("diagnostic-only collapsed geometry settlement") {
                                val geometry = collapseGeometry()
                                stableFrames = if (geometry == previousGeometry) stableFrames + 1 else 0
                                previousGeometry = geometry
                                observedFrames++
                                if (observedFrames <= 6) println("Identity collapse diagnostic frame=$observedFrames $geometry")
                                stableFrames >= 3 && composition?.isIdle() == true
                            }
                            println("Identity collapse settled after=$observedFrames frames ${collapseGeometry()}")
                            captureHistory("identity-collapse-failure-settled-font${scale.toInt()}")
                        } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                        throw failure
                    }
                    assertTrue(nodes().any { hasText(it, olderIdentity) })
                    assertEquals(listOf(older, latest), state.value.entries)
                    assertEquals(priorActions, actions)
                }
                click("Resume")
                assertEquals(priorActions + "resume:${latest.id}", actions)
                reveal("Hide identity", requireTouch = true)
                assertTrue(requireNotNull(action("Hide identity").config[SemanticsActions.RequestFocus].action).invoke())
                frame("older identity focus restored explicitly") { action("Hide identity").config[SemanticsProperties.Focused] }
                for ((phase, bytes, label) in listOf(
                    Triple(TransferPhase.AwaitingAcceptance, 0L, "Waiting for the recipient"),
                    Triple(TransferPhase.Sending, 1536L, "Sending"),
                    Triple(TransferPhase.Completed, 2048L, "Delivered and verified"),
                )) {
                    latest = latest.copy(phase = phase, transferredBytes = bytes)
                    state.value = state.value.copy(entries = listOf(older, latest))
                    frame("latest transfer $phase") {
                        nodes().count { hasText(it, label) } == if (phase == TransferPhase.Completed) 2 else 1
                    }
                    assertHistoryIdentityAndOrder()
                    assertEquals(priorActions + "resume:${latest.id}", actions)
                }
                recipientLabels.value = listOf(
                    TransferRecipientLabel(recipient, "Research team", "QA desktop"),
                    TransferRecipientLabel(latestPeer, "Research team", "QA desktop"))
                val olderNamedPeer = "To QA desktop · ${recipient.deviceId.take(12)}"
                val latestNamedPeer = "To QA desktop · ${latestPeer.deviceId.take(12)}"
                frame("same-name completed peers retain distinct device suffixes") {
                    nodes().any { hasText(it, olderNamedPeer) } && nodes().any { hasText(it, latestNamedPeer) }
                }
                assertTrue(text(latestNamedPeer).positionInRoot.y < text(olderNamedPeer).positionInRoot.y)
                assertEquals(olderIdentityId, action("Hide identity").id)
                assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                reveal("Transfers")
                captureHistory("newest-complete")
                if (width == 360) {
                    val shortLayout = mutableListOf<TextLayoutResult>()
                    assertTrue(requireNotNull(text(olderNamedPeer).config[SemanticsActions.GetTextLayoutResult].action).invoke(shortLayout))
                    assertEquals(1, shortLayout.single().lineCount)
                    val longName = "Research laptop used for the shared editorial workspace"
                    val largeLabel = "To $longName · ${recipient.deviceId.take(12)}"
                    textScale.value = 2f
                    recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", longName))
                    frame("the receipt keeps a full named identity at 2×") { nodes().any { hasText(it, largeLabel) } }
                    assertFullText(largeLabel)
                    val largeLayout = mutableListOf<TextLayoutResult>()
                    assertTrue(requireNotNull(text(largeLabel).config[SemanticsActions.GetTextLayoutResult].action).invoke(largeLayout))
                    assertTrue(largeLayout.single().lineCount > 1)
                    captureHistory("completed-named-peer-font2")
                    textScale.value = 1f
                }
                val multilingual = "رایانه\u200cکار 👩\u200d💻"
                val multilingualLabel = "To $multilingual · ${recipient.deviceId.take(12)}"
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", multilingual))
                frame("ordinary multilingual names preserve joining characters") { nodes().any { hasText(it, multilingualLabel) } }
                assertFullText(multilingualLabel)
                val plainRecipient = "To device ${recipient.deviceId.take(12)}"
                val formattedDeviceId = recipient.deviceId.chunked(8).joinToString("\u200B")
                for (invalid in listOf("Connected device", "QA\nDesktop", "QA\u202eDesktop", "\uDB40\uDC61", "A".repeat(257), formattedDeviceId)) {
                    recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", "QA desktop"))
                    frame("current valid label is visible before invalid-name substitution") { nodes().any { hasText(it, olderNamedPeer) } }
                    recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", invalid))
                    frame("unusable receipt name falls back to the device identity") {
                        nodes().any { hasText(it, plainRecipient) } && nodes().none { hasText(it, olderNamedPeer) }
                    }
                }
                // Distinguish exact peers even when their device IDs share the visible prefix.
                val colliding = latest.copy(recipient = latestPeer.copy(
                    deviceId = recipient.deviceId.take(12) + "9".repeat(52)))
                recipientLabels.value = listOf(
                    TransferRecipientLabel(recipient, "Research team", "QA desktop"),
                    TransferRecipientLabel(colliding.recipient, "Other account", "Lab desktop"))
                state.value = state.value.copy(entries = listOf(older, colliding))
                frame("distinct devices extend their matching short prefix") {
                    nodes().any { hasText(it, "To QA desktop · ${recipient.deviceId.take(13)}") } &&
                        nodes().any { hasText(it, "To Lab desktop · ${colliding.recipient.deviceId.take(13)}") }
                }
                val otherAccount = colliding.copy(recipient = colliding.recipient.copy(deviceId = recipient.deviceId))
                recipientLabels.value = listOf(
                    TransferRecipientLabel(recipient, "Research team", "QA desktop"),
                    TransferRecipientLabel(otherAccount.recipient, "Other account", "Lab desktop"))
                state.value = state.value.copy(entries = listOf(older, otherAccount))
                frame("the same device ID is distinguished by exact account") {
                    nodes().any { hasText(it, "$olderNamedPeer · Account ${recipient.accountId.take(12)}") } &&
                        nodes().any { hasText(it, "To Lab desktop · ${recipient.deviceId.take(12)} · Account ${otherAccount.recipient.accountId.take(12)}") }
                }
                assertTrue(nodes().any { hasText(it, olderIdentity) })
                assertEquals(olderIdentityId, action("Hide identity").id)
                assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                recipientLabels.value = emptyList()
                state.value = state.value.copy(owner = owner.copy(accountGeneration = owner.accountGeneration + 1))
                frame("new owner does not inherit history disclosures") { !nodes().any { hasText(it, "Hide identity") } }
                assertFalse(nodes().any { hasText(it, olderIdentity) || hasText(it, latestIdentity) })

                // Timing belongs only to a completed fresh attempt, never to restored history.
                state.value = state.value.copy(entries = listOf(completed))
                frame("completed history without timing") {
                    nodes().any { hasText(it, "Delivered and verified") } && !nodes().any { hasText(it, "Receipt details") }
                }
                val measured = completed.copy(timing = TransferTimingSummary(2048, 250_000_000, 2_000_000_000))
                state.value = state.value.copy(entries = listOf(measured.copy(phase = TransferPhase.Sending)))
                frame("timing is not exposed before completion") { nodes().any { hasText(it, "Sending") } }
                assertFalse(nodes().any { hasText(it, "Receipt details") })
                state.value = state.value.copy(entries = listOf(measured))
                frame("completed measured receipt available") { nodes().any { hasText(it, "Receipt details") } }
                click("Identity details")
                frame("measured identity expanded") { nodes().any { hasText(it, "Hide identity") } }
                val measuredIdentityId = action("Hide identity").id
                click("Receipt details")
                frame("timing receipt expanded") { nodes().any { hasText(it, "Hide receipt") } }
                val measuredReceiptId = action("Hide receipt").id
                val timingText = transferTimingPresentation(requireNotNull(measured.timing))
                val timingLines = listOf(timingText.payload, timingText.rate, timingText.confirmation,
                    "Confirmation wait includes waiting for the recipient to save and confirm.")
                for (line in timingLines) assertFullText(line)
                assertTrue("All four timing lines fit after ordinary scroll", timingLines.all { visible(text(it)) })
                assertEquals(measuredIdentityId, action("Hide identity").id)
                assertEquals(measuredReceiptId, action("Hide receipt").id)
                assertTrue(action("Hide receipt").config[SemanticsProperties.Focused])
                assertTrue(nodes().any { hasText(it, olderIdentity) })
                captureHistory("sender-timing")
                click("Hide receipt")
                frame("timing receipt dismissed") { nodes().none { hasText(it, timingText.payload) } }
                assertTrue(action("Receipt details").config[SemanticsProperties.Focused])
                assertEquals(measuredIdentityId, action("Hide identity").id)
                assertTrue(nodes().any { hasText(it, olderIdentity) })
                state.value = state.value.copy(entries = listOf(completed))
                frame("restored history has no empty timing disclosure") {
                    !nodes().any { hasText(it, "Receipt details") || hasText(it, "Hide receipt") }
                }
                assertFalse(nodes().any { hasText(it, timingText.payload) || hasText(it, timingText.rate) })
                assertEquals(priorActions + "resume:${latest.id}", actions)

                if (width == 360) {
                    val repeatedName = "Trip receipt.txt"
                    val firstReceipt = saved.copy(id = "settled-first", offer = offer.copy(id = "1".repeat(32), fileName = repeatedName))
                    val secondReceipt = saved.copy(id = "settled-second", offer = offer.copy(id = "2".repeat(32), fileName = repeatedName))
                    val thirdReceipt = saved.copy(id = "settled-third", offer = offer.copy(id = "3".repeat(32), fileName = "Tickets.txt"))
                    val rows = listOf(thirdReceipt, firstReceipt, secondReceipt)
                    val previous = state.value
                    val beforeDisclosure = actions.toList()
                    textScale.value = 2f
                    state.value = previous.copy(entries = rows)
                    frame("three settled receipts at 2×") {
                        nodes().count { hasText(it, "Saved earlier · Current file not rechecked") } == 3 &&
                            nodes().any { hasText(it, "Transfer 22222222…") }
                    }
                    val scrolling = scroll()
                    val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                    val delta = text("Transfers").positionInRoot.y - scrolling.boundsInRoot.top
                    val expected = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                    assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    frame("same history heading anchor") {
                        kotlin.math.abs(scroll().config[SemanticsProperties.VerticalScrollAxisRange].value() - expected) <= .5f
                    }
                    val duplicateTitles = nodes().filter { hasText(it, repeatedName) }.sortedBy { it.positionInRoot.y }
                    assertEquals(2, duplicateTitles.size)
                    val rowPitch = duplicateTitles[1].positionInRoot.y - duplicateTitles[0].positionInRoot.y
                    val fullyVisibleTitles = nodes().count { (hasText(it, repeatedName) || hasText(it, "Tickets.txt")) && visible(it) }
                    println("Settled receipt start-to-start at 2×: ${rowPitch}px; fully visible headings: $fullyVisibleTitles")
                    captureHistory("settled-receipts-font2")
                    val newestTurn = "Transfer 22222222…"
                    val nextTurn = "Transfer 11111111…"
                    assertTrue(nodes().none { hasText(it, "Identity details") || hasText(it, "Receipt details") })
                    for (label in listOf(newestTurn, nextTurn, "Tickets.txt")) {
                        val node = action(label)
                        assertEquals(androidx.compose.ui.semantics.Role.Button, node.config[SemanticsProperties.Role])
                        assertTrue(node.size.width >= 48 && node.size.height >= 48)
                    }
                    controller.windowFocusChanged(true)
                    frame("owned receipt window receives keyboard input") {
                        controller.get().window.decorView.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard
                    }
                    reveal(newestTurn, requireTouch = true)
                    assertTrue(requireNotNull(action(newestTurn).config[SemanticsActions.RequestFocus].action).invoke())
                    frame("keyboard focus on the first duplicate receipt") {
                        action(newestTurn).config[SemanticsProperties.Focused] && visible(action(newestTurn))
                    }
                    assertReceiptOutline(action(newestTurn), "saved focused", true)
                    val firstFocus = action(newestTurn).id
                    fun pressEnter() {
                        val down = controller.get().dispatchKeyEvent(android.view.KeyEvent(
                            android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))
                        val up = controller.get().dispatchKeyEvent(android.view.KeyEvent(
                            android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))
                        assertTrue("Focused receipt handles Enter down and up", down && up)
                    }
                    pressEnter()
                    frame("Enter expands only the focused duplicate and keeps focus") {
                        action(newestTurn).id == firstFocus && action(newestTurn).config[SemanticsProperties.Focused] &&
                            action(newestTurn).config[SemanticsProperties.StateDescription] == "Expanded" &&
                            nodes().any { hasText(it, "Transfer reference\n${secondReceipt.offer!!.id}") } &&
                            nodes().none { hasText(it, "Transfer reference\n${firstReceipt.offer!!.id}") }
                    }
                    pressEnter()
                    frame("Enter collapses to the same duplicate receipt heading") {
                        action(newestTurn).id == firstFocus && action(newestTurn).config[SemanticsProperties.Focused] &&
                            action(newestTurn).config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            visible(action(newestTurn)) && nodes().none { hasText(it, "Transfer reference\n${secondReceipt.offer!!.id}") }
                    }
                    val key = android.view.KeyEvent.KEYCODE_TAB
                    for (direction in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                        controller.get().dispatchKeyEvent(android.view.KeyEvent(direction, key))
                    }
                    frame("Tab moves from the first settled receipt to the next") {
                        action(nextTurn).config[SemanticsProperties.Focused]
                    }
                    assertEquals(rows, state.value.entries)
                    assertEquals(beforeDisclosure, actions)
                    state.value = previous
                    textScale.value = 1f
                    frame("restored prior history") { nodes().none { hasText(it, repeatedName) } }
                }

                if (width == 360) {
                    val repeatedName = "A long historical outgoing receipt filename that must wrap without hiding its full name.txt"
                    val restoredFirst = completed.copy(id = "restored-delivered-first", offer = offer.copy(
                        id = "a".repeat(32), fileName = repeatedName), restoredVerifiedOutgoing = true)
                    val restoredSecond = restoredFirst.copy(id = "restored-delivered-second", offer = offer.copy(
                        id = "b".repeat(32), fileName = repeatedName))
                    val rows = listOf(restoredFirst, restoredSecond)
                    val priorState = state.value
                    val unchangedActions = actions.toList()
                    for (scale in listOf(1f, 2f)) {
                        textScale.value = scale
                        val size = formatTransferBytes(checkNotNull(restoredFirst.offer).size)
                        val toRecipient = "To device ${recipient.deviceId.take(12)}"
                        val legacyRows = rows.map { it.copy(restoredVerifiedOutgoing = false) }
                        fun present(deliveredRows: List<TransferView>, titleDisclosure: Boolean) {
                            state.value = priorState.copy(entries = deliveredRows)
                            frame("matched outgoing rows at $scale, title disclosure=$titleDisclosure") {
                                nodes().count { hasText(it, "Delivered and verified") } == 2 &&
                                    nodes().count { hasText(it, "Identity details") } == if (titleDisclosure) 0 else 2
                            }
                            assertEquals(2, nodes().count { hasText(it, size) })
                            assertEquals(2, nodes().count { hasText(it, toRecipient) })
                            assertTrue(nodes().any { hasText(it, "Transfer bbbbbbbb…") })
                            assertTrue(nodes().any { hasText(it, "Transfer aaaaaaaa…") })
                            assertTrue(nodes().none { hasText(it, "Receipt details") })
                        }
                        present(rows, titleDisclosure = true)
                        val scrolling = scroll()
                        val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                        val headingOffset = range.value() + text("Transfers").positionInRoot.y - scrolling.boundsInRoot.top
                        val commonOffset = Math.round(headingOffset.coerceIn(0f, range.maxValue())).toFloat()
                        val viewport = scrolling.boundsInRoot
                        fun titleTops(label: String): List<Pair<Float, Boolean>> {
                            val container = scroll()
                            val axis = container.config[SemanticsProperties.VerticalScrollAxisRange]
                            assertEquals(viewport, container.boundsInRoot)
                            assertTrue("Matched scroll offset is available", commonOffset <= axis.maxValue())
                            val delta = commonOffset - axis.value()
                            if (delta != 0f) assertTrue(requireNotNull(container.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                            frame("matched scroll offset at $scale for $label") {
                                kotlin.math.abs(scroll().config[SemanticsProperties.VerticalScrollAxisRange].value() - commonOffset) <= .5f
                            }
                            val titles = nodes().filter { hasText(it, repeatedName) }.sortedBy { it.positionInRoot.y }
                            assertEquals(2, titles.size)
                            val positions = titles.map { title ->
                                assertTrue(title.positionInRoot.y.isFinite() && title.size.width > 0 && title.size.height > 0)
                                val layouts = mutableListOf<TextLayoutResult>()
                                assertTrue(requireNotNull(title.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                                val layout = layouts.single { it.layoutInput.text.text == repeatedName }
                                assertEquals(repeatedName.length, layout.getLineEnd(layout.lineCount - 1))
                                assertTrue((0 until layout.lineCount).none(layout::isLineEllipsized))
                                title.positionInRoot.y to visible(title)
                            }
                            captureHistory("restored-delivered-pitch-$label-font${scale.toInt()}")
                            return positions
                        }
                        present(legacyRows, titleDisclosure = false)
                        val legacyTops = titleTops("before")
                        present(rows, titleDisclosure = true)
                        val compactTops = titleTops("after")
                        val legacyPitch = legacyTops[1].first - legacyTops[0].first
                        val compactPitch = compactTops[1].first - compactTops[0].first
                        println("Restored outgoing receipt pitch at ${width}x$height, font=$scale, theme=$mode, " +
                            "host density=${controller.get().resources.displayMetrics.density}, scroll=$commonOffset: " +
                            "(top px, fully visible) before=$legacyTops ($legacyPitch px), after=$compactTops ($compactPitch px)")
                        assertTrue("Compact delivery uses less space between laid-out titles", compactPitch > 0f && compactPitch < legacyPitch)
                        val newest = "Transfer bbbbbbbb…"
                        val oldest = "Transfer aaaaaaaa…"
                        val collapsed = action(newest)
                        assertTrue(hasText(collapsed, repeatedName))
                        assertEquals(androidx.compose.ui.semantics.Role.Button, collapsed.config[SemanticsProperties.Role])
                        assertEquals("Show identity details", collapsed.config[SemanticsActions.OnClick].label)
                        assertTrue(collapsed.size.height >= 48f * controller.get().resources.displayMetrics.density)
                        reveal(newest, requireTouch = true)
                        val layouts = mutableListOf<TextLayoutResult>()
                        assertTrue(requireNotNull(action(newest).config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val titleLayout = layouts.single { it.layoutInput.text.text == repeatedName }
                        assertEquals(repeatedName.length, titleLayout.getLineEnd(titleLayout.lineCount - 1))
                        assertTrue((0 until titleLayout.lineCount).none(titleLayout::isLineEllipsized))
                        fun sampleReceiptOutline(stage: String, outlineExpected: Boolean): Pair<androidx.compose.ui.unit.IntSize, androidx.compose.ui.geometry.Offset> {
                            val row = action(newest)
                            assertTrue("The entire receipt control is in view", visible(row))
                            val density = controller.get().resources.displayMetrics.density
                            val title = nodes(unmerged = true).single { node ->
                                hasText(node, repeatedName) && node.positionInRoot.y >= row.positionInRoot.y &&
                                    node.positionInRoot.y + node.size.height <= row.positionInRoot.y + row.size.height
                            }
                            val relativeTitle = title.positionInRoot - row.positionInRoot
                            assertTrue("Filename clears the outline and chevron", relativeTitle.x >= 3f * density &&
                                relativeTitle.y >= 3f * density && relativeTitle.x + title.size.width <= row.size.width - 26f * density &&
                                relativeTitle.y + title.size.height <= row.size.height - 3f * density)
                            assertReceiptOutline(row, stage, outlineExpected)
                            captureHistory("restored-delivered-outline-$stage-font${scale.toInt()}")
                            return row.size to relativeTitle
                        }
                        assertFalse(action(newest).config.contains(SemanticsProperties.Focused) &&
                            action(newest).config[SemanticsProperties.Focused])
                        val unfocusedGeometry = sampleReceiptOutline("unfocused", false)
                        controller.windowFocusChanged(true)
                        assertTrue(requireNotNull(action(newest).config[SemanticsActions.RequestFocus].action).invoke())
                        frame("restored heading takes keyboard focus") {
                            action(newest).config[SemanticsProperties.Focused] && visible(action(newest))
                        }
                        assertEquals(unfocusedGeometry, sampleReceiptOutline("focused", true))
                        val focusId = action(newest).id
                        fun keyPress(key: Int) {
                            for (direction in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                                controller.get().dispatchKeyEvent(android.view.KeyEvent(direction, key))
                            }
                        }
                        keyPress(android.view.KeyEvent.KEYCODE_ENTER)
                        frame("expanded restored delivery keeps focus and shows only the chosen identity") {
                            action(newest).id == focusId && action(newest).config[SemanticsProperties.Focused] &&
                                action(newest).config[SemanticsActions.OnClick].label == "Hide identity details" &&
                                visible(action(newest)) && nodes().any { hasText(it, "Transfer reference\n${restoredSecond.offer!!.id}") } &&
                                nodes().any { hasText(it, olderIdentity) } &&
                                nodes().none { hasText(it, "Transfer reference\n${restoredFirst.offer!!.id}") }
                        }
                        // Sample the visible title before reviewing identity text, which may scroll it offscreen.
                        assertEquals(unfocusedGeometry, sampleReceiptOutline("expanded", true))
                        assertFullText(olderIdentity)
                        captureHistory("restored-delivered-expanded-font${scale.toInt()}")
                        keyPress(android.view.KeyEvent.KEYCODE_ENTER)
                        frame("collapsed delivered receipt keeps the same visible keyboard stop") {
                            action(newest).id == focusId && action(newest).config[SemanticsProperties.Focused] &&
                                action(newest).config[SemanticsProperties.StateDescription] == "Collapsed" && visible(action(newest)) &&
                                nodes().none { hasText(it, olderIdentity) }
                        }
                        assertEquals(unfocusedGeometry, sampleReceiptOutline("collapsed", true))
                        captureHistory("restored-delivered-collapsed-font${scale.toInt()}")
                        keyPress(android.view.KeyEvent.KEYCODE_TAB)
                        frame("Tab reaches the other restored delivery") { action(oldest).config[SemanticsProperties.Focused] }
                        assertEquals(rows, state.value.entries)
                    }
                    for (exception in listOf(
                        restoredFirst.copy(error = "History needs attention"),
                        restoredFirst.copy(sessionCleanupPending = true),
                        restoredFirst.copy(canResolve = true),
                        restoredFirst.copy(timing = TransferTimingSummary(2048, 250_000_000, 2_000_000_000)),
                        restoredFirst.copy(restoredVerifiedOutgoing = false),
                        restoredFirst.copy(transferredBytes = 0),
                        restoredFirst.copy(incoming = true),
                    )) {
                        state.value = priorState.copy(entries = listOf(exception))
                        frame("non-quiet delivered row keeps the separate details and actions") {
                            nodes().any { hasText(it, "Identity details") }
                        }
                        assertTrue(nodes().none { hasText(it, repeatedName) && it.config.contains(SemanticsActions.OnClick) })
                        if (exception.sessionCleanupPending) assertFullText("Finish session cleanup")
                        if (exception.timing != null) assertFullText("Receipt details")
                        exception.error?.let { assertFullText(it) }
                    }
                    assertEquals(unchangedActions, actions)
                    state.value = priorState
                    textScale.value = 1f
                    frame("restored prior history after delivered receipt checks") { nodes().none { hasText(it, repeatedName) } }
                }

                // Only clean terminal receipts compact; exact current peer labels never replace identity.
                val terminal = saved.copy(id = "terminal-summary")
                state.value = state.value.copy(entries = listOf(terminal))
                val terminalSize = formatTransferBytes(checkNotNull(terminal.offer).size)
                val terminalFallback = "From device ${recipient.deviceId.take(12)}"
                val terminalNamed = "From QA desktop · ${recipient.deviceId.take(12)}"
                frame("compact incoming receipt keeps truthful outcome and a single size") {
                    nodes().any { hasText(it, "Saved to selected location") } && nodes().any { hasText(it, terminalSize) }
                }
                assertFalse(nodes().any { hasText(it, "$terminalSize / $terminalSize") })
                assertFullText("Saved earlier · Current file not rechecked")
                click(savedTitle)
                frame("terminal exact identity expanded") { nodes().any { hasText(it, olderIdentity) } }
                val terminalIdentityId = action(savedTitle).id
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", "QA desktop"))
                frame("terminal uses its exact resolved peer") { nodes().any { hasText(it, terminalNamed) } }
                assertFullText(terminalNamed)
                receiptDirectoryAvailable.value = false
                frame("failed refresh hides a previously resolved receipt name") { nodes().any { hasText(it, terminalFallback) } }
                assertFalse(nodes().any { hasText(it, terminalNamed) })
                receiptDirectoryAvailable.value = true
                frame("successful directory restores the exact receipt name") { nodes().any { hasText(it, terminalNamed) } }
                assertEquals(terminalIdentityId, action(savedTitle).id)
                assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                // Matching only one half of the identity, ambiguous matches and placeholder/raw labels are not names.
                val sameDeviceOtherAccount = recipient.copy(accountId = latestPeer.accountId)
                val labelCases = listOf(
                    emptyList(),
                    listOf(TransferRecipientLabel(sameDeviceOtherAccount, "Research team", "Wrong account")),
                    listOf(TransferRecipientLabel(recipient.copy(deviceId = latestPeer.deviceId), "Research team", "Wrong device")),
                    listOf(TransferRecipientLabel(recipient, "Research team", "First name"),
                        TransferRecipientLabel(recipient, "Research team", "Second name")),
                ) + listOf("", "Connected device", "Unnamed device", recipient.deviceId,
                    recipient.deviceId.chunked(8).joinToString("\u200B")).map {
                    listOf(TransferRecipientLabel(recipient, "Research team", it))
                }
                for (labels in labelCases) {
                    recipientLabels.value = labels
                    val expectedIdentity = if (labels.singleOrNull()?.recipient == sameDeviceOtherAccount)
                        "$terminalFallback · Account ${recipient.accountId.take(12)}" else terminalFallback
                    frame("terminal falls back to its own identity: $expectedIdentity") {
                        nodes().any { hasText(it, expectedIdentity) }
                    }
                    assertFalse(nodes().any { hasText(it, terminalNamed) })
                    assertEquals(terminalIdentityId, action(savedTitle).id)
                    assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                    assertTrue(nodes().any { hasText(it, olderIdentity) })
                }
                recipientLabels.value = emptyList()
                for (scale in listOf(2f, 1f)) {
                    textScale.value = scale
                    frame("terminal receipt reflows at text scale $scale") { columnsMatch(width == 900 && scale == 1f) }
                    assertFullText("Saved to selected location")
                    assertFullText(terminalSize)
                    assertFullText(terminalFallback)
                    assertFullText("Saved earlier · Current file not rechecked")
                    assertFullText(olderIdentity)
                    assertEquals(terminalIdentityId, action(savedTitle).id)
                    assertTrue(action(savedTitle).config[SemanticsProperties.Focused])
                    val receiptWarning = "Already received and verified earlier. Acknowledging this receipt does not write the document again; its current contents have not been rechecked."
                    assertFullText(receiptWarning)
                    click(savedTitle)
                    frame("terminal details collapse without losing focus") {
                        nodes().none { hasText(it, olderIdentity) || hasText(it, receiptWarning) } &&
                            action(savedTitle).config[SemanticsProperties.Focused] && visible(action(savedTitle))
                    }
                    assertEquals(terminalIdentityId, action(savedTitle).id)
                    assertEquals("Collapsed", action(savedTitle).config[SemanticsProperties.StateDescription])
                    if (scale == 2f) {
                        reveal(savedTitle, requireTouch = true)
                        captureHistory("terminal-summary-font2")
                    }
                    click(savedTitle)
                    frame("terminal identity restored") { nodes().any { hasText(it, olderIdentity) } }
                }
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "Research team", "QA desktop"))
                for (unresolved in listOf(
                    terminal.copy(error = "Current save error"),
                    terminal.copy(phase = TransferPhase.Completed, sessionCleanupPending = true),
                    terminal.copy(canResolve = true),
                    terminal.copy(transferredBytes = 1024),
                    terminal.copy(phase = TransferPhase.Receiving),
                )) {
                    state.value = state.value.copy(entries = listOf(unresolved))
                    frame("unresolved or active row keeps full identity summary") {
                        nodes().any { hasText(it, "Account ${recipient.accountId.take(12)}") }
                    }
                    assertFalse(nodes().any { hasText(it, terminalNamed) })
                    assertFullText("Account ${recipient.accountId.take(12)}")
                    unresolved.error?.let { assertFullText(it) }
                    if (unresolved.sessionCleanupPending) assertFullText("Finish session cleanup")
                }
                recipientLabels.value = emptyList()
                state.value = state.value.copy(entries = listOf(completed))
                frame("terminal checks restore prior history state") { nodes().any { hasText(it, "Delivered and verified") } }
                assertEquals(priorActions + "resume:${latest.id}", actions)

                // Restore loads outgoing work before replay can append an older saved receipt.
                // Priority follows work/attention, not arrival time, filename or an invented timestamp.
                val priorityActions = actions.toList()
                val pendingName = "Unfinished restored copy.txt"
                val receiptName = "Earlier saved receipt.txt"
                var restoredPending = completed.copy(id = "priority-restored", recipient = latestPeer,
                    offer = offer.copy(fileName = pendingName), phase = TransferPhase.ReadyToResume, transferredBytes = 0)
                val replayedReceipt = saved.copy(id = "priority-replayed", offer = offer.copy(fileName = receiptName))
                recipientLabels.value = emptyList()
                state.value = state.value.copy(entries = listOf(restoredPending, replayedReceipt))
                fun assertPriorityOrder(vararg names: String) {
                    names.forEach { name -> assertEquals(1, nodes().count { hasText(it, name) }) }
                    names.toList().zipWithNext().forEach { (earlier, later) ->
                        assertTrue("$earlier remains before $later", text(earlier).positionInRoot.y < text(later).positionInRoot.y)
                    }
                    assertEquals(names.size, state.value.entries.size)
                }
                frame("restored unfinished work precedes replayed terminal receipt") {
                    nodes().any { hasText(it, pendingName) } && nodes().any { hasText(it, receiptName) } &&
                        text(pendingName).positionInRoot.y < text(receiptName).positionInRoot.y
                }
                assertPriorityOrder(pendingName, receiptName)
                assertEquals(listOf(restoredPending, replayedReceipt), state.value.entries)
                assertEquals(0L, state.value.entries.first().transferredBytes)
                assertFullText("No file data confirmed in this attempt · ${formatTransferBytes(offer.size)} file")
                assertFullText("Saved earlier · Current file not rechecked")
                reveal("Transfers")
                captureHistory("restored-action-priority")
                click("Resume")
                assertEquals(priorityActions + "resume:${restoredPending.id}", actions)
                click("Identity details") // First row is the exact restored outgoing peer, not the receipt.
                frame("restored pending identity expanded") { nodes().any { hasText(it, latestIdentity) } }
                val priorityIdentityId = action("Hide identity").id
                reveal("Hide identity", requireTouch = true)
                assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                fun observePriorityFocus(stage: String) {
                    val node = action("Hide identity")
                    println("History priority focus $stage viewport=${width}x$height id=${node.id} " +
                        "position=${node.positionInRoot} size=${node.size} bounds=${node.boundsInRoot} " +
                        "touch=${node.touchBoundsInRoot} scroll=${scroll().config[SemanticsProperties.VerticalScrollAxisRange].value()} " +
                        "viewportBounds=${scroll().boundsInRoot} visible=${visible(node)}")
                }
                observePriorityFocus("before completion")
                restoredPending = restoredPending.copy(phase = TransferPhase.Completed, transferredBytes = offer.size)
                state.value = state.value.copy(entries = listOf(restoredPending, replayedReceipt))
                frame("completion restores reverse insertion order within terminal receipts") {
                    nodes().any { hasText(it, "Delivered and verified") } &&
                        text(receiptName).positionInRoot.y < text(pendingName).positionInRoot.y
                }
                // Observe immediately, before full-text helpers or reveal can change scroll position.
                observePriorityFocus("after completion before reveal")
                assertPriorityOrder(receiptName, pendingName)
                assertEquals(priorityIdentityId, action("Hide identity").id)
                assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                assertTrue("Completed row keeps its focused disclosure visible after moving groups", visible(action("Hide identity")))
                val movedTouch = action("Hide identity").touchBoundsInRoot
                val movedViewport = scroll().boundsInRoot
                val movedDensity = controller.get().resources.displayMetrics.density
                assertTrue("Moved disclosure retains its full 48dp touch target",
                    movedTouch.width >= 48f * movedDensity && movedTouch.height >= 48f * movedDensity &&
                        movedTouch.left.isFinite() && movedTouch.top.isFinite() && movedTouch.right.isFinite() && movedTouch.bottom.isFinite() &&
                        movedTouch.left >= movedViewport.left && movedTouch.top >= movedViewport.top &&
                        movedTouch.right <= movedViewport.right && movedTouch.bottom <= movedViewport.bottom)
                assertTrue(nodes().any { hasText(it, latestIdentity) })
                assertFalse(nodes().any { hasText(it, olderIdentity) })
                captureHistory("completed-priority-focus")
                assertFullText(latestIdentity)
                reveal("Hide identity", requireTouch = true)
                assertEquals(priorityIdentityId, action("Hide identity").id)
                assertTrue(action("Hide identity").config[SemanticsProperties.Focused])
                click("Hide identity")
                frame("moved disclosure collapses its own identity only") { nodes().none { hasText(it, latestIdentity) } }
                val movedToggle = nodes().single { it.id == priorityIdentityId }
                assertTrue(hasText(movedToggle, "Identity details"))
                assertTrue(movedToggle.config[SemanticsProperties.Focused])
                assertEquals(priorityActions + "resume:${restoredPending.id}", actions)

                // Both groups retain their previous reverse insertion order, including terminal warnings/debt.
                val firstWork = restoredPending.copy(phase = TransferPhase.ReadyToResume, transferredBytes = 0)
                val secondWork = firstWork.copy(id = "priority-second", offer = offer.copy(fileName = "Another unfinished copy.txt"))
                val oldReceipt = completed.copy(id = "priority-old", offer = offer.copy(fileName = "Older completed copy.txt"))
                val groupRows = listOf(firstWork, oldReceipt, secondWork, replayedReceipt)
                state.value = state.value.copy(entries = groupRows)
                frame("two work rows and two receipts") { nodes().any { hasText(it, "Another unfinished copy.txt") } }
                assertPriorityOrder("Another unfinished copy.txt", pendingName, receiptName, "Older completed copy.txt")
                assertEquals(groupRows, state.value.entries)
                for (debt in listOf(oldReceipt.copy(sessionCleanupPending = true), oldReceipt.copy(canResolve = true),
                    oldReceipt.copy(error = "A visible terminal warning"))) {
                    state.value = state.value.copy(entries = listOf(firstWork, debt, secondWork, replayedReceipt))
                    frame("terminal warning or debt retains attention priority") {
                        text("Older completed copy.txt").positionInRoot.y < text(pendingName).positionInRoot.y
                    }
                    assertPriorityOrder("Another unfinished copy.txt", "Older completed copy.txt", pendingName, receiptName)
                    assertEquals(listOf(firstWork, debt, secondWork, replayedReceipt), state.value.entries)
                    debt.error?.let { assertFullText(it) }
                    if (debt.sessionCleanupPending) assertFullText("Finish session cleanup")
                }
                assertEquals(priorityActions + "resume:${restoredPending.id}", actions)
                state.value = state.value.copy(entries = listOf(completed))
                frame("priority checks restore the prior history") { nodes().none { hasText(it, pendingName) } }

                val declined = completed.copy(id = "declined-offer", phase = TransferPhase.Declined,
                    transferredBytes = 0)
                state.value = TransferSnapshot(owner, listOf(declined), null, false, true)
                frame("recipient decline is a terminal history outcome") {
                    nodes().any { hasText(it, "Declined by the recipient") }
                }
                assertFullText("Declined by the recipient")
                assertFalse(nodes().any { hasText(it, "Resume") ||
                    hasText(it, "Resuming checks the recipient's saved position.") })
                assertEquals(priorityActions + "resume:${restoredPending.id}", actions)

                // A result from an attempt observed here must not disappear behind
                // old resumable work. Restored terminal history is still lower priority.
                for (scale in listOf(1f, 2f)) {
                    textScale.value = scale
                    val currentName = "Current outgoing file.txt"
                    val live = completed.copy(id = "observed-$scale", offer = offer.copy(fileName = currentName),
                        phase = TransferPhase.AwaitingAcceptance, transferredBytes = 0)
                    val ended = live.copy(phase = TransferPhase.Declined)
                    fun observeCurrent() {
                        state.value = TransferSnapshot(owner, listOf(firstWork, oldReceipt, live), null,
                            false, false, TransferStartBlock.ActiveTransfer)
                        frame("current outgoing attempt is observed at font $scale") {
                            nodes().any { hasText(it, "Waiting for the recipient") } &&
                                text(currentName).positionInRoot.y < text(pendingName).positionInRoot.y
                        }
                    }
                    observeCurrent()
                    assertPriorityOrder(currentName, pendingName, "Older completed copy.txt")
                    val rowTitleId = text(currentName).id
                    reveal("Identity details", requireTouch = true)
                    val identityId = action("Identity details").id
                    assertTrue(requireNotNull(action("Identity details").config[SemanticsActions.RequestFocus].action).invoke())
                    frame("current transfer identity focused") { action("Identity details").config[SemanticsProperties.Focused] }
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt, ended),
                        canStartTransfer = true, startBlock = null)
                    frame("observed decline remains before old unfinished work") {
                        nodes().any { hasText(it, "Declined by the recipient") } &&
                            text(currentName).positionInRoot.y < text(pendingName).positionInRoot.y
                    }
                    assertPriorityOrder(currentName, pendingName, "Older completed copy.txt")
                    assertEquals(rowTitleId, text(currentName).id)
                    assertEquals(identityId, action("Identity details").id)
                    assertTrue(action("Identity details").config[SemanticsProperties.Focused])
                    assertEquals(listOf(firstWork, oldReceipt, ended), state.value.entries)
                    assertFullText(currentName)
                    assertFullText("Declined by the recipient")
                    captureHistory("observed-declined-font${scale.toInt()}")
                    // The old recovery control still belongs to the old transfer.
                    reveal("Resume", requireTouch = true)
                    assertFullText(pendingName)
                    assertEquals(1, nodes().count { hasText(it, "Resume") && it.config.contains(SemanticsActions.OnClick) })
                    assertEquals(priorityActions + "resume:${restoredPending.id}", actions)

                    val changedRecipient = ended.copy(recipient = recipient.copy(deviceId = "9".repeat(64)))
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt, changedRecipient))
                    frame("recipient replacement clears observation") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt, ended))
                    frame("old identity returning as a receipt is not promoted") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    observeCurrent()
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt),
                        canStartTransfer = true, startBlock = null)
                    frame("missing current entry clears observation") { nodes().none { hasText(it, currentName) } }
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt, ended))
                    frame("same ID restored without an active observation stays in history") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    observeCurrent()
                    state.value = TransferSnapshot(owner.copy(providerGeneration = "replacement-provider"),
                        listOf(firstWork, oldReceipt, ended), null, false, true)
                    frame("replacement owner never inherits a foreground receipt") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    assertPriorityOrder(pendingName, currentName, "Older completed copy.txt")
                    observeCurrent()
                    state.value = state.value.copy(entries = listOf(firstWork, oldReceipt, ended), retiring = true,
                        canStartTransfer = false, startBlock = null)
                    frame("retirement clears foreground observation") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    state.value = state.value.copy(retiring = false, canStartTransfer = true)
                    frame("ready owner does not re-promote its retired receipt") {
                        text(pendingName).positionInRoot.y < text(currentName).positionInRoot.y
                    }
                    assertEquals(priorityActions + "resume:${restoredPending.id}", actions)
                }
                textScale.value = 1f
                // The receiver can retain more bytes than the last checkpoint this sender saw.
                // A new unapproved attempt must not present its reset count as remote data loss.
                val checkpointOffer = offer.copy(size = 2L * 1024 * 1024)
                val pausedCheckpoint = completed.copy(id = "checkpoint-attempt", offer = checkpointOffer,
                    phase = TransferPhase.ReadyToResume, transferredBytes = 192L * 1024)
                val lastConfirmed = "Last confirmed: ${formatTransferBytes(192L * 1024)} / ${formatTransferBytes(checkpointOffer.size)}"
                val noConfirmed = "No file data confirmed in this attempt · ${formatTransferBytes(checkpointOffer.size)} file"
                val resumeHelp = "Resuming checks the recipient's saved position."
                val checkpointActions = actions.toList()
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "QA account", "QA desktop"))
                state.value = TransferSnapshot(owner, listOf(pausedCheckpoint), null, false, true)
                frame("paused sender exposes last confirmed checkpoint") {
                    nodes().any { hasText(it, lastConfirmed) } && nodes().any { hasText(it, "Resume") }
                }
                frame("restored actionable history gets one compact default") {
                    action("Recipient").config[SemanticsProperties.StateDescription] == if (width == 360) "Collapsed" else "Expanded"
                }
                assertFullText(lastConfirmed)
                assertFalse(nodes().any { hasText(it, resumeHelp) })
                reveal("Resume", requireTouch = true)
                assertFalse(action("Resume").config.contains(SemanticsProperties.Disabled))
                captureHistory("checkpoint-paused")
                if (width == 360) {
                    assertFalse(nodes().any { hasText(it, "Choose files") })
                    assertFullText("1 recipient")
                    click("Send a file")
                    frame("explicit new send expands without choosing a file") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                            action("Recipient").config[SemanticsProperties.Focused] &&
                            !action("Choose files").config.contains(SemanticsProperties.Disabled)
                    }
                    assertEquals(checkpointActions, actions)
                }
                click("Recipient")
                frame("idle disclosure uses a singular recipient count") {
                    action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                        nodes().any { hasText(it, "1 recipient") }
                }
                assertFullText("1 recipient")
                click("Recipient")
                frame("idle recipient chooser is restored") { nodes().any { hasText(it, "Choose files") } }
                reveal("Resume", requireTouch = true)
                assertTrue(visible(text(lastConfirmed)))
                click("Resume")
                assertEquals(checkpointActions + "resume:${pausedCheckpoint.id}", actions)
                // Automatic compact collapse must not discard a currently focused composer control.
                reveal("Choose files", requireTouch = true)
                assertTrue(requireNotNull(action("Choose files").config[SemanticsActions.RequestFocus].action).invoke())
                frame("composer owns focus before the active transition") { action("Choose files").config[SemanticsProperties.Focused] }
                val awaitingCheckpoint = pausedCheckpoint.copy(phase = TransferPhase.AwaitingAcceptance, transferredBytes = 0)
                state.value = state.value.copy(entries = listOf(awaitingCheckpoint), canStartTransfer = false,
                    startBlock = TransferStartBlock.ActiveTransfer)
                frame("unapproved resume has no confirmed file data") {
                    nodes().any { hasText(it, noConfirmed) } && nodes().any { hasText(it, "Cancel") } &&
                        !nodes().any { hasText(it, resumeHelp) || hasText(it, lastConfirmed) }
                }
                frame("recipient presentation follows the actual width") {
                    action("Recipient").config[SemanticsProperties.StateDescription] == if (width == 360) "Collapsed" else "Expanded"
                }
                val disclosureId = action("Recipient").id
                if (width == 360) {
                    assertTrue(action("Recipient").config[SemanticsProperties.Focused])
                    assertFalse(nodes().any { hasText(it, "Choose files") })
                    val summary = "To QA desktop · QA account"
                    val fallback = "To device ${recipient.deviceId.take(12)} · Account ${recipient.accountId.take(12)}"
                    assertFullText(summary)
                    val knownLabels = recipientLabels.value
                    val unrelated = TransferRecipientLabel(
                        TransferRecipient("8".repeat(64), "9".repeat(64)), "Another account", "Another desktop")
                    recipientLabels.value = listOf(unrelated) + knownLabels
                    frame("collapsed recipient matches the exact active target") { nodes().any { hasText(it, summary) } }
                    assertEquals(disclosureId, action("Recipient").id)
                    assertTrue(action("Recipient").config[SemanticsProperties.Focused])
                    for (labels in listOf(
                        listOf(unrelated),
                        listOf(TransferRecipientLabel(recipient, recipient.accountId, "   ")),
                        knownLabels + TransferRecipientLabel(recipient, "Conflicting account", "Conflicting desktop"),
                    )) {
                        recipientLabels.value = labels
                        frame("missing or ambiguous recipient labels retain exact identity fallback") {
                            nodes().any { hasText(it, fallback) } && !nodes().any { hasText(it, summary) }
                        }
                        assertFullText(fallback)
                        assertEquals(disclosureId, action("Recipient").id)
                        assertTrue(action("Recipient").config[SemanticsProperties.Focused])
                        assertEquals("Collapsed", action("Recipient").config[SemanticsProperties.StateDescription])
                    }
                    recipientLabels.value = knownLabels
                    frame("restored current labels keep the user's collapsed state") { nodes().any { hasText(it, summary) } }
                    assertFullText(summary)
                    click("Recipient")
                }
                frame("user can review the inactive recipient chooser") {
                    action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                        action("Choose files").config.contains(SemanticsProperties.Disabled)
                }
                reveal("Recipient", requireTouch = true)
                assertTrue(requireNotNull(action("Recipient").config[SemanticsActions.RequestFocus].action).invoke())
                frame("recipient disclosure owns focus") { action("Recipient").config[SemanticsProperties.Focused] }
                val activeError = "The recipient list could not refresh. The current transfer is unchanged."
                state.value = state.value.copy(error = activeError, entries = listOf(awaitingCheckpoint.copy(
                    phase = TransferPhase.Sending, transferredBytes = 256L * 1024)))
                frame("checkpoint and error updates preserve the explicit expansion") {
                    action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                        nodes().any { hasText(it, activeError) }
                }
                assertEquals(disclosureId, action("Recipient").id)
                assertTrue(action("Recipient").config[SemanticsProperties.Focused])
                assertFullText(activeError)
                assertTrue(action("Choose files").config.contains(SemanticsProperties.Disabled))
                if (width == 360) captureHistory("recipient-expanded-error")
                reveal("Cancel", requireTouch = true)
                assertTrue(requireNotNull(action("Cancel").config[SemanticsActions.RequestFocus].action).invoke())
                frame("active Cancel owns focus") { action("Cancel").config[SemanticsProperties.Focused] }
                val activeCancelId = action("Cancel").id
                val confirmed512 = "Last confirmed: ${formatTransferBytes(512L * 1024)} / ${formatTransferBytes(checkpointOffer.size)} · 25%"
                state.value = state.value.copy(entries = listOf(awaitingCheckpoint.copy(
                    phase = TransferPhase.Sending, transferredBytes = 512L * 1024)))
                frame("another checkpoint updates the same active card") { nodes().any { hasText(it, confirmed512) } }
                assertEquals(activeCancelId, action("Cancel").id)
                assertTrue(action("Cancel").config[SemanticsProperties.Focused])
                assertEquals("Expanded", action("Recipient").config[SemanticsProperties.StateDescription])
                state.value = state.value.copy(startBlock = TransferStartBlock.SessionClosing,
                    entries = listOf(awaitingCheckpoint.copy(phase = TransferPhase.Completed,
                        transferredBytes = checkpointOffer.size)))
                frame("completion preserves explicit recipient expansion while cleanup blocks admission") {
                    nodes().any { hasText(it, "Delivered and verified") } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                        action("Choose files").config.contains(SemanticsProperties.Disabled)
                }
                state.value = state.value.copy(error = null, startBlock = TransferStartBlock.SessionClosing,
                    entries = listOf(pausedCheckpoint.copy(transferredBytes = 512L * 1024,
                        phase = TransferPhase.Interrupted, sessionCleanupPending = true)))
                frame("cleanup guidance remains available without collapse") {
                    nodes().any { hasText(it, "Finish session cleanup") } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded"
                }
                reveal("Finish session cleanup", requireTouch = true)
                assertFalse(action("Finish session cleanup").config.contains(SemanticsProperties.Disabled))
                state.value = state.value.copy(entries = listOf(pausedCheckpoint.copy(transferredBytes = 512L * 1024)),
                    canStartTransfer = true, startBlock = null)
                frame("idle admission restores the full chooser") { !action("Choose files").config.contains(SemanticsProperties.Disabled) }
                click("Resume")
                reveal("Refresh devices", requireTouch = true)
                assertTrue(requireNotNull(action("Refresh devices").config[SemanticsActions.RequestFocus].action).invoke())
                frame("persistent Refresh owns focus before collapse") { action("Refresh devices").config[SemanticsProperties.Focused] }
                val refreshId = action("Refresh devices").id
                state.value = state.value.copy(entries = listOf(awaitingCheckpoint), canStartTransfer = false,
                    startBlock = TransferStartBlock.ActiveTransfer)
                frame("the next active attempt gets its own compact default") {
                    nodes().any { hasText(it, noConfirmed) } && nodes().any { hasText(it, "Cancel") } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == if (width == 360) "Collapsed" else "Expanded"
                }
                assertEquals(refreshId, action("Refresh devices").id)
                assertTrue("Collapse must not steal focus from surviving Refresh", action("Refresh devices").config[SemanticsProperties.Focused])
                if (width == 360) {
                    fun renderedScale(): Float? {
                        val layouts = mutableListOf<TextLayoutResult>()
                        val read = text(noConfirmed).config[SemanticsActions.GetTextLayoutResult].action
                        return if (read?.invoke(layouts) == true) layouts.singleOrNull()?.layoutInput?.density?.fontScale else null
                    }
                    textScale.value = 2f
                    frame("doubled text retains the collapsed choice") {
                        renderedScale() == 2f &&
                            action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            !nodes().any { hasText(it, "Choose files") }
                    }
                    assertFullText(noConfirmed)
                    assertFullText("To QA desktop · QA account")
                    reveal("Cancel", requireTouch = true)
                    reveal("Recipient", requireTouch = true)
                    captureHistory("recipient-collapsed-font2")
                    click("Recipient")
                    frame("expanded chooser at doubled text") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                            action("Choose files").config.contains(SemanticsProperties.Disabled)
                    }
                    assertFullText("QA desktop")
                    assertFullText("QA account")
                    assertRecipientActions("Identity details")
                    reveal("Recipient", requireTouch = true)
                    captureHistory("recipient-expanded-font2")
                    textScale.value = 1f
                    frame("restoring text size preserves explicit expansion") {
                        renderedScale() == 1f && action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded"
                    }
                    click("Recipient")
                }
                assertEquals(checkpointActions + List(2) { "resume:${pausedCheckpoint.id}" }, actions)
                assertFullText(noConfirmed)
                reveal("Cancel", requireTouch = true)
                assertTrue("Unconfirmed explanation remains visible with Cancel", visible(text(noConfirmed)))
                val cancelId = action("Cancel").id
                captureHistory("checkpoint-waiting")
                click("Cancel")
                assertEquals(checkpointActions + List(2) { "resume:${pausedCheckpoint.id}" } + "cancel:${pausedCheckpoint.id}", actions)
                assertEquals(cancelId, action("Cancel").id)
                assertTrue(action("Cancel").config[SemanticsProperties.Focused])
                state.value = state.value.copy(entries = listOf(awaitingCheckpoint.copy(phase = TransferPhase.Cancelled)),
                    canStartTransfer = true, startBlock = null)
                frame("cancelled unapproved attempt retains honest unknown progress") {
                    nodes().any { hasText(it, "Cancelled") } && nodes().any { hasText(it, noConfirmed) } &&
                        !nodes().any { hasText(it, "Cancel") || hasText(it, "Resume") }
                }
                assertFullText(noConfirmed)
                reveal(noConfirmed)
                captureHistory("checkpoint-cancelled")
                for ((incoming, phase) in listOf(true to TransferPhase.Receiving,
                    true to TransferPhase.SavedToProvider, false to TransferPhase.Completed)) {
                    val bytes = if (phase == TransferPhase.Receiving) 192L * 1024 else checkpointOffer.size
                    val expected = if (phase == TransferPhase.Receiving) {
                        transferProgressPresentation(phase, bytes, checkpointOffer.size).let {
                            it.byteLabel + (it.percent?.let { percent -> " · $percent%" } ?: "")
                        }
                    } else formatTransferBytes(checkpointOffer.size)
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint.copy(incoming = incoming,
                        phase = phase, transferredBytes = bytes)))
                    frame("incoming or completed progress retains its meaning: $phase") {
                        nodes().any { hasText(it, expected) } && !nodes().any { hasText(it, noConfirmed) || hasText(it, lastConfirmed) }
                    }
                    assertFullText(expected)
                }
                assertEquals(checkpointActions + List(2) { "resume:${pausedCheckpoint.id}" } + "cancel:${pausedCheckpoint.id}", actions)
                if (width == 360) {
                    val unchangedActions = actions.toList()
                    val cleanupMessage = "A transfer connection still needs to close. Review its status in Transfers."
                    state.value = state.value.copy(canStartTransfer = false, startBlock = TransferStartBlock.SessionClosing)
                    frame("terminal collapsed choice retains admission guidance") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            nodes().any { hasText(it, cleanupMessage) } &&
                            nodes().none { hasText(it, "Choose files") || hasText(it, "Send a file") }
                    }
                    assertFullText(cleanupMessage)
                    state.value = state.value.copy(canStartTransfer = true, startBlock = null)
                    frame("settled receipt offers an explicit next-file entry point") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            nodes().any { hasText(it, "Send a file") }
                    }
                    val currentLabels = recipientLabels.value
                    recipientLabels.value = emptyList()
                    frame("a missing current recipient cannot be selected from a receipt") {
                        nodes().none { hasText(it, "Send a file") || hasText(it, "Choose files") }
                    }
                    recipientLabels.value = currentLabels + TransferRecipientLabel(
                        TransferRecipient("8".repeat(64), "9".repeat(64)), "Another account", "Another desktop")
                    frame("new current choices preserve the terminal disclosure state") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            nodes().any { hasText(it, "Send a file") }
                    }
                    reveal("Send a file", requireTouch = true)
                    click("Send a file")
                    frame("next-file action reveals choices without choosing an arbitrary recipient") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                            nodes().count { hasText(it, "Choose files") } == 2 &&
                            action("Recipient").config[SemanticsProperties.Focused]
                    }
                    assertEquals(unchangedActions, actions)
                    click("Recipient")
                    frame("recipient choices can be collapsed again") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed"
                    }
                    state.value = state.value.copy(owner = owner.copy(accountGeneration = owner.accountGeneration + 1))
                    frame("replacement owner starts with visible current recipient choices") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                            nodes().count { hasText(it, "Choose files") } == 2
                    }
                    assertEquals(unchangedActions, actions)
                    // A new owner may publish recipients/history in separate snapshots.
                    // Loading, blocked admission and errors must not consume its default.
                    fun focusedDisclosure(id: Int): Boolean {
                        val node = nodes().singleOrNull { it.id == id && hasText(it, "Recipient") &&
                            it.config.contains(SemanticsActions.OnClick) } ?: return false
                        val touch = node.touchBoundsInRoot
                        val viewport = scroll().boundsInRoot
                        val minimum = 48f * controller.get().resources.displayMetrics.density
                        return !node.config.contains(SemanticsProperties.Disabled) &&
                            node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused] &&
                            visible(node) && touch.width >= minimum && touch.height >= minimum &&
                            touch.left >= viewport.left && touch.top >= viewport.top &&
                            touch.right <= viewport.right && touch.bottom <= viewport.bottom
                    }
                    fun freshHistory(entries: List<TransferView>, error: String? = null,
                        canStart: Boolean = true, block: TransferStartBlock? = null): Int {
                        // Refresh is deliberately disabled while recipients load. The
                        // disclosure stays enabled and focusing it does not toggle it.
                        reveal("Recipient", requireTouch = true)
                        val disclosure = action("Recipient")
                        assertFalse(disclosure.config.contains(SemanticsProperties.Disabled))
                        assertTrue(requireNotNull(disclosure.config[SemanticsActions.RequestFocus].action).invoke())
                        frame("same visible Recipient owns focus before owner replacement") { focusedDisclosure(disclosure.id) }
                        state.value = TransferSnapshot(requireNotNull(state.value.owner).copy(
                            accountGeneration = requireNotNull(state.value.owner).accountGeneration + 1), entries, error, false, canStart, block)
                        return disclosure.id
                    }
                    recipientLabels.value = currentLabels
                    recipientsLoading.value = true
                    val loadingDisclosure = freshHistory(emptyList())
                    frame("loading new owner starts expanded with the same visible focused disclosure") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" && focusedDisclosure(loadingDisclosure)
                    }
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint))
                    frame("loading history keeps chooser visible") { nodes().any { hasText(it, checkpointOffer.fileName) } &&
                        nodes().any { hasText(it, "Ready to resume") } && nodes().any { hasText(it, lastConfirmed) } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    recipientsLoading.value = false
                    // Workspace local recipient/picker errors are separate from snapshot.error.
                    restoredComposerReady.value = false
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint.copy(offer = checkpointOffer.copy(fileName = "History after a recipient refresh error.txt"))))
                    frame("Workspace local error or picker keeps the chooser expanded") { nodes().any { hasText(it, "History after a recipient refresh error.txt") } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    assertNull(state.value.error)
                    restoredComposerReady.value = true
                    state.value = state.value.copy(error = "Transfer history could not refresh")
                    frame("snapshot error also keeps the chooser expanded") { nodes().any { hasText(it, "Transfer history could not refresh") } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    state.value = state.value.copy(error = null, canStartTransfer = false, startBlock = TransferStartBlock.DocumentClosing)
                    val documentClosing = "Waiting for a document operation to finish closing before a new file can be chosen."
                    frame("document closure retains the disabled chooser and guidance") { nodes().any { hasText(it, documentClosing) } &&
                        action("Choose files").config.contains(SemanticsProperties.Disabled) &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    state.value = state.value.copy(canStartTransfer = true, startBlock = null)
                    frame("only the settled restored result applies the compact default") {
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            focusedDisclosure(loadingDisclosure) && nodes().any { hasText(it, "Send a file") }
                    }
                    click("Send a file")
                    val manualDisclosure = action("Recipient").id
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint.copy(transferredBytes = 256L * 1024)))
                    textScale.value = 2f
                    frame("late history and font changes retain manual expansion") { action("Recipient").id == manualDisclosure &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                        action("Recipient").config[SemanticsProperties.Focused] }
                    assertFullText("Choose files")
                    textScale.value = 1f
                    freshHistory(emptyList())
                    frame("new owner clears previous manual choice") { nodes().none { hasText(it, checkpointOffer.fileName) } &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    reveal("Choose files", requireTouch = true)
                    assertTrue(requireNotNull(action("Choose files").config[SemanticsActions.RequestFocus].action).invoke())
                    frame("chooser focus precedes late restored history") { action("Choose files").config[SemanticsProperties.Focused] }
                    val focusedChooser = action("Choose files").id
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint))
                    frame("late history does not hide a focused chooser") { nodes().any { hasText(it, checkpointOffer.fileName) } &&
                        nodes().any { hasText(it, "Ready to resume") } && nodes().any { hasText(it, lastConfirmed) } &&
                        action("Choose files").id == focusedChooser && action("Choose files").config[SemanticsProperties.Focused] &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    explicitRecipientSelection.value = true
                    val routeHistoryName = "History beside the explicit device send route.txt"
                    freshHistory(listOf(pausedCheckpoint.copy(offer = checkpointOffer.copy(fileName = routeHistoryName))))
                    frame("explicit Devices send route is actually composed and remains expanded") {
                        nodes().any { hasText(it, routeHistoryName) } &&
                        composition?.isIdle() == true &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" &&
                        nodes().any { hasText(it, "Choose files") } }
                    explicitRecipientSelection.value = false
                    state.value = state.value.copy(entries = listOf(pausedCheckpoint.copy(transferredBytes = 256L * 1024)))
                    frame("clearing the explicit route does not belatedly collapse it") {
                        nodes().none { hasText(it, routeHistoryName) } &&
                        composition?.isIdle() == true &&
                        action("Recipient").config[SemanticsProperties.StateDescription] == "Expanded" }
                    assertEquals(unchangedActions, actions)
                }
                inspectPausedReferences()
                val incomingSession = "incoming-session-not-the-offer-reference"
                val incomingCopy = completed.copy(id = incomingSession, incoming = true, offer = firstOffer,
                    phase = TransferPhase.SavedToProvider)
                state.value = TransferSnapshot(owner.copy(accountGeneration = 200), listOf(incomingCopy), null, false, true)
                frame("single incoming receipt does not add a compact disambiguation line") {
                    nodes().count { hasText(it, longName) } == 1 &&
                        nodes().none { hasText(it, "Transfer ${firstOffer.id}") || hasText(it, "Transfer 12345678…") }
                }
                val beforeIncomingDisclosure = actions.toList()
                assertFalse(action("Identity details").config.contains(SemanticsProperties.ContentDescription))
                click("Identity details")
                frame("incoming disclosure uses protocol offer not local session ID") {
                    nodes().any { hasText(it, "Transfer reference\n${firstOffer.id}") }
                }
                assertFullText("Transfer reference\n${firstOffer.id}")
                assertFalse(nodes().any { hasText(it, "Transfer reference\n$incomingSession") })
                assertEquals(listOf(incomingCopy), state.value.entries)
                assertEquals(beforeIncomingDisclosure, actions)
                val beforeRecipientSelection = actions.toList()
                state.value = TransferSnapshot(owner.copy(accountGeneration = 201), emptyList(), null, false, true)
                recipientLabels.value = listOf(TransferRecipientLabel(recipient, "QA account", "QA desktop"))
                explicitRecipientSelection.value = true
                frame("explicit recipient choice is available") {
                    nodes().any { hasText(it, "Choose files") } &&
                        !action("Choose files").config.contains(SemanticsProperties.Disabled)
                }
                click("Choose files")
                assertEquals(beforeRecipientSelection + "select", actions)
                assertEquals(listOf(recipient), selectedRecipients)
            } catch (failure: Throwable) {
                primaryFailure = failure
                throw failure
            } finally {
                var cleanupFailure: Throwable? = null
                for (cleanup in listOf<() -> Unit>({ host?.disposeComposition() }, { controller.close() },
                    { composition?.close() },
                    { ShadowChoreographer.setFrameDelay(delay) }, { ShadowChoreographer.setPaused(paused) })) {
                    try { cleanup() } catch (failure: Throwable) {
                        val previous = cleanupFailure
                        if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                    }
                }
                cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
            }
        }
    }
}
